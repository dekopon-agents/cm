//! Keep the loop and its workers off Cargo's output path. Only the loop owns
//! this checkout. Publish each copy by rename, never by writing a running file.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::signal::unix::{SignalKind, signal};

use super::Interrupt;
use crate::error::Error;
use crate::git::{self, Oid};
use crate::spawn::{self, Class, Mode, Spec};

pub(super) struct Reload {
    checkout: PathBuf,
    image: Image,
    failure: Option<Failure>,
}

enum Image {
    Original,
    Copied { next: PathBuf },
}

// A compiler diagnostic can change from one retry to the next. Announce
// each failed step once until it recovers or the requested commit changes.
#[derive(PartialEq)]
enum Failure {
    Isolate,
    Check,
    Update(Oid),
    Build(Oid),
    Install(Oid),
    Exec(Oid),
}

impl Reload {
    pub(super) fn start(checkout: PathBuf) -> Self {
        let mut reload = Self {
            checkout,
            image: Image::Original,
            failure: None,
        };
        if let Err(cause) = spawn::reap_detached() {
            tracing::warn!("cm run: reaping workers: {cause}");
        }
        reload.isolate();
        reload
    }

    fn isolate(&mut self) {
        match isolate(&self.checkout) {
            Ok(next) => self.image = Image::Copied { next },
            Err(error) => self.failed(Failure::Isolate, error),
        }
    }

    fn failed(&mut self, step: Failure, reason: Error) {
        if self.failure.as_ref() != Some(&step) {
            tracing::warn!(
                "cm run: reload failed: {reason}. Keeping this version and retrying next pass"
            );
            self.failure = Some(step);
        }
    }

    pub(super) async fn between_passes(
        &mut self,
        interrupt: &mut Interrupt,
        began: Instant,
        every: Duration,
    ) -> bool {
        if interrupt.wait(Duration::ZERO).await {
            return true;
        }
        match &self.image {
            Image::Original => self.isolate(),
            Image::Copied { next } => {
                match update(self.checkout.clone(), next.clone(), interrupt).await {
                    Err((step, error)) => self.failed(step, error),
                    Ok(None) => self.failure = None,
                    Ok(Some(tip)) => {
                        if interrupt.wait(Duration::ZERO).await {
                            return true;
                        }
                        let step = Failure::Exec(tip.clone());
                        if self.failure.as_ref() != Some(&step) {
                            tracing::info!("cm run: reloading at commit {tip}");
                        }
                        self.failed(step, exec(next));
                    }
                }
            }
        }
        idle(interrupt, every.saturating_sub(began.elapsed())).await
    }
}

async fn update(
    checkout: PathBuf,
    next: PathBuf,
    interrupt: &mut Interrupt,
) -> Result<Option<Oid>, (Failure, Error)> {
    let Interrupt::Listening(signal) = interrupt else {
        return Ok(None);
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut build = tokio::task::spawn_blocking(move || prepare(&checkout, &next, &flag));
    let result = tokio::select! {
        biased;
        _ = signal.recv() => {
            *interrupt = Interrupt::Stopped;
            cancel.store(true, Ordering::Relaxed);
            // Wait for the process runner to stop and reap the whole tool group.
            build.await
        }
        result = &mut build => result,
    }
    .map_err(|cause| {
        (
            Failure::Check,
            Error::Input(format!("reload task: {cause}")),
        )
    })?;
    if matches!(interrupt, Interrupt::Stopped) {
        if let Err((_, cause)) = result {
            tracing::debug!("cm run: reload interrupted: {cause}");
        }
        return Ok(None);
    }
    result
}

async fn idle(interrupt: &mut Interrupt, duration: Duration) -> bool {
    let wait = interrupt.wait(duration);
    tokio::pin!(wait);
    // Register before draining exits, including those during exec. No
    // command is in flight here, even on cancellation of a build.
    let mut children = signal(SignalKind::child());
    loop {
        if let Err(cause) = spawn::reap_detached() {
            tracing::warn!("cm run: reaping workers: {cause}");
            return wait.await;
        }
        let children = match &mut children {
            Err(cause) => {
                tracing::warn!("cm run: listening for worker exits: {cause}");
                return wait.await;
            }
            Ok(children) => children,
        };
        tokio::select! {
            stopped = &mut wait => return stopped,
            _ = children.recv() => {}
        }
    }
}

fn isolate(checkout: &Path) -> Result<PathBuf, Error> {
    git::top(checkout)?;
    let root = checkout
        .canonicalize()
        .map_err(|e| Error::io(checkout, e))?;
    let a = root.join("target/cm-loop/a/cm");
    let b = root.join("target/cm-loop/b/cm");
    let current =
        std::env::current_exe().map_err(|e| Error::Input(format!("cannot find cm: {e}")))?;
    // Alternate slots so a failed exec leaves current_exe() usable for new
    // launches. Workers still running from a previous slot keep their inode.
    if current == a {
        return Ok(b);
    }
    if current == b {
        return Ok(a);
    }
    copy(&current, &a)?;
    Err(exec(&a))
}

fn copy(source: &Path, destination: &Path) -> Result<(), Error> {
    let dir = destination
        .parent()
        .ok_or_else(|| Error::Input(format!("{} has no parent", destination.display())))?;
    fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let temp = tempfile::NamedTempFile::new_in(dir)
        .map_err(|e| Error::io(dir, e))?
        .into_temp_path();
    fs::copy(source, &temp).map_err(|e| Error::io(source, e))?;
    temp.persist(destination)
        .map_err(|e| Error::io(destination, e.error))
}

fn exec(path: &Path) -> Error {
    let cause = Spec::new(path).args(std::env::args_os().skip(1)).exec();
    Error::io(path, cause)
}

fn build_commit(revision: &str) -> Result<Oid, Error> {
    let commit = revision
        .strip_prefix("commit ")
        .ok_or_else(|| Error::Input(format!("this cm has no build commit ({revision})")))?;
    Oid::parse(commit).map_err(Error::Input)
}

fn prepare(
    checkout: &Path,
    next: &Path,
    cancelled: &AtomicBool,
) -> Result<Option<Oid>, (Failure, Error)> {
    let Some(tip) = newer(checkout, cancelled).map_err(|e| (Failure::Check, e))? else {
        return Ok(None);
    };
    advance(checkout, &tip).map_err(|e| (Failure::Update(tip.clone()), e))?;
    build(checkout, cancelled).map_err(|e| (Failure::Build(tip.clone()), e))?;
    install(checkout, next, &tip, cancelled).map_err(|e| (Failure::Install(tip.clone()), e))?;
    Ok(Some(tip))
}

fn newer(checkout: &Path, cancelled: &AtomicBool) -> Result<Option<Oid>, Error> {
    let built = build_commit(env!("CM_BUILD_REVISION"))?;
    git::top(checkout)?;
    let tip = git::fetch_reload(checkout, cancelled)?;
    Ok((built != tip && git::ancestor(checkout, &built, &tip)?).then_some(tip))
}

fn advance(checkout: &Path, tip: &Oid) -> Result<(), Error> {
    // HEAD can already be at tip after a failed build. Conversely, merge
    // --ff-only also succeeds when HEAD is *ahead* of the requested commit.
    if !git::bytes(
        checkout,
        &["status", "--porcelain", "--untracked-files=normal"],
    )?
    .is_empty()
    {
        return Err(Error::Input(format!(
            "{} has local changes",
            checkout.display()
        )));
    }
    git::git(checkout, &["merge", "--quiet", "--ff-only", tip.as_str()])?;
    let head = git::head(checkout)?;
    if &head != tip {
        return Err(Error::Input(format!(
            "checkout is at {head}, expected origin/main at {tip}"
        )));
    }
    Ok(())
}

fn build(checkout: &Path, cancelled: &AtomicBool) -> Result<(), Error> {
    let command = "cargo build --release --locked";
    let output = Spec::new("cargo")
        .current_dir(checkout)
        .args(["build", "--release", "--locked"])
        .start_until(command, Mode::run(Class::Build), cancelled)?;
    if !output.status.success() {
        return Err(Error::Tool {
            command: command.to_owned(),
            why: format!("{}: {}", output.status, git::stderr(&output)),
        });
    }
    Ok(())
}

fn install(checkout: &Path, next: &Path, tip: &Oid, cancelled: &AtomicBool) -> Result<(), Error> {
    copy(&checkout.join("target/release/cm"), next)?;
    // A successful build can still yield an old artifact or a binary with
    // no embedded commit. Neither can take over this loop.
    let version = Spec::new(next)
        .arg("--version")
        .start("cm --version", Mode::run(Class::Probe))?;
    let reported = String::from_utf8_lossy(&version.stdout);
    if !version.status.success() || !reported.trim_end().ends_with(&format!("(commit {tip})")) {
        return Err(Error::Tool {
            command: "cm --version".to_owned(),
            why: format!(
                "expected commit {tip}, got {} ({}) {}",
                reported.trim(),
                version.status,
                git::stderr(&version)
            ),
        });
    }
    // A client that cannot read what the API it calls sends stops every card it reaches.
    // Keep this version until the API or the client moves.
    let check = Spec::new(next).args(["api", "check"]).start_until(
        "cm api check",
        Mode::run(Class::Probe),
        cancelled,
    )?;
    if !check.status.success() {
        let stderr = git::stderr(&check);
        let reason = stderr.lines().last().unwrap_or_default();
        return Err(Error::Tool {
            command: "cm api check".to_owned(),
            why: format!(
                "{} ({})",
                reason.strip_prefix("cm: ").unwrap_or(reason),
                check.status
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn no_build_commit_is_a_reload_failure() {
        let error = super::build_commit("no commit").unwrap_err();
        assert!(error.to_string().contains("no build commit"));
    }
}
