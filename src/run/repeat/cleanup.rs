//! Only a card's current standing ends retry recovery. A release, a submission
//! or a missing board row says nothing about the need for a previous clone.

use std::collections::{BTreeMap, btree_map::Entry};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Pass;
use crate::Ctx;
use crate::api::types::StateView;
use crate::error::Error;
use crate::id::{Id, same};
use crate::run::{
    DUTY_FAILED, history,
    setup::{lock_log, log_path},
};
use crate::setup::{self, Outcome, Stage};
use crate::spawn::{Class, Mode, Spec};
use crate::telemetry::Span;
use crate::worktree::{self, ClaimFile, Owner};

impl Pass<'_> {
    pub(super) async fn cleanup(&mut self, ctx: &Ctx, epoch: &Id, lineage: &str, trace: &Span) {
        let Ok(config) = self.config else { return };
        let mut finished = BTreeMap::new();
        let failed = |error| {
            trace.error(DUTY_FAILED);
            eprintln!("cm run: cleanup: {error}");
        };
        for (lane, settings) in &config.runner.lanes {
            let Some(root) = settings.worktrees() else {
                continue;
            };
            // Serialize recovery with the pass that may still be recording or
            // removing a clone, including when two loops share this root.
            let _guard = match exclusive(root) {
                Ok(Some(guard)) => guard,
                Ok(None) => continue,
                Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    failed(error);
                    continue;
                }
            };
            if let Err(error) = recover(ctx, root, epoch, lane, &failed) {
                failed(error);
                continue;
            }
            let mut logs = match self.history.directories(lane) {
                Ok(dirs) => dirs,
                Err(error) => {
                    failed(error);
                    continue;
                }
            };
            if let Some(current) = &settings.logs
                && !current.as_os_str().is_empty()
            {
                logs.push(current.clone());
            }
            let entries = match fs::read_dir(root) {
                Ok(entries) => entries,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => {
                    failed(Error::io(root, e));
                    continue;
                }
            };
            for entry in entries {
                let attempt = match entry
                    .map_err(|e| Error::io(root, e))
                    .and_then(|entry| Attempt::open(entry, epoch, lane, &logs))
                {
                    Ok(Some(attempt)) => attempt,
                    Ok(None) => continue,
                    Err(error) => {
                        failed(error);
                        continue;
                    }
                };
                if self.interrupted().await {
                    return;
                }
                let card = &attempt.file.card;
                let done = match finished.entry(card.to_ascii_lowercase()) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => {
                        let done = match is_finished(epoch, lineage, card).await {
                            Ok(done) => done,
                            Err(error) => {
                                failed(error);
                                false
                            }
                        };
                        entry.insert(done);
                        done
                    }
                };
                if done
                    && !self.interrupted().await
                    && let Err(error) = attempt.clean(ctx, root)
                {
                    failed(error);
                }
            }
        }
    }
}

async fn is_finished(epoch: &Id, lineage: &str, card: &str) -> Result<bool, Error> {
    let view = history::standing(epoch, card).await?;
    if !same(&view.line.card, card) || view.lineage != lineage {
        return Err(Error::BadReply {
            operation: "get_card",
            why: format!("expected {card} in the current epoch lineage"),
        });
    }
    Ok(matches!(
        view.detail.standing,
        StateView::DoneView(_)
            | StateView::JudgedView(_)
            | StateView::ForcedView(_)
            | StateView::CancelledView(_)
    ))
}

struct Attempt {
    dir: PathBuf,
    file: ClaimFile,
    log: fs::File,
    path: PathBuf,
}

fn real(path: &Path, check: fn(&fs::Metadata) -> bool) -> Result<bool, Error> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(check(&meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io(path, e)),
    }
}

impl Attempt {
    fn open(
        entry: fs::DirEntry,
        epoch: &Id,
        lane: &str,
        logs: &[PathBuf],
    ) -> Result<Option<Self>, Error> {
        let dir = entry.path();
        if !entry.file_type().map_err(|e| Error::io(&dir, e))?.is_dir()
            || !real(&dir.join(".cm"), fs::Metadata::is_dir)?
            || !real(&dir.join(worktree::CLAIM), fs::Metadata::is_file)?
            || !real(&dir.join(".git"), fs::Metadata::is_dir)?
        {
            return Ok(None);
        }
        let file = ClaimFile::read(&dir)?;
        if file.epoch != *epoch
            || !same(file.lane.as_str(), lane)
            || entry.file_name() != file.launch.as_str()
        {
            return Ok(None);
        }
        if file.owner == Some(Owner::Manual) {
            return Ok(None);
        }
        let Some(path) = launch_log(logs, &file)? else {
            return Ok(None);
        };
        let Some(log) = lock_log(&path)? else {
            return Ok(None);
        };
        if path.starts_with(dir.canonicalize().map_err(|e| Error::io(&dir, e))?) {
            return Err(Error::Input(format!(
                "{} holds its launch log",
                dir.display()
            )));
        }
        Ok(Some(Self {
            dir,
            file,
            log,
            path,
        }))
    }

    fn clean(&self, ctx: &Ctx, root: &Path) -> Result<(), Error> {
        // A manual resume can enter an existing attempt without inheriting
        // the original log. It holds a shared lock on the directory instead.
        let Some(guard) = exclusive(&self.dir)? else {
            return Ok(());
        };
        let meta = guard.metadata().map_err(|e| Error::io(&self.dir, e))?;
        let pending = Pending {
            epoch: self.file.epoch.clone(),
            lane: self.file.lane.clone(),
            launch: self.file.launch.clone(),
            card: self.file.card.clone(),
            dev: meta.dev(),
            ino: meta.ino(),
            phase: Phase::Checking,
        };
        let record = pending.record(root);
        if real(&record, |_| true)? {
            // Recovery reported a failure. Never overwrite its evidence.
            return Ok(());
        }
        self.verify(&self.dir)?;
        if let Some(reason) = worktree::retain(&self.dir)? {
            if !pending.notified(root)? {
                pending.commit(ctx, root, Phase::Kept(reason.to_string()))?;
            }
            return Ok(());
        }

        // Take the clone out of reach of writers at the launch path, then
        // validate the actual directory we took. Until Removing is durable,
        // a restart puts it back and starts the checks from scratch.
        let staged = pending.staged(root);
        if real(&staged, |_| true)? {
            return Err(Error::Stale(format!("{} already exists", staged.display())));
        }
        setup::write(&record, &pending)?;
        fs::rename(&self.dir, &staged).map_err(|e| Error::io(&self.dir, e))?;
        let check = (|| {
            pending.verify(&staged)?;
            // The old name is gone, but a cwd or open file still reaches
            // this clone. Wait for those writers *before* the last Git reads
            // so even a writer that exits during the probe is accounted for.
            if !alone(&staged, &guard)? {
                return Ok(Phase::Checking);
            }
            let reason = worktree::recheck(&staged)?;
            self.verify(&staged)?;
            Ok(match reason {
                None => Phase::Removing,
                Some(reason) => Phase::Kept(reason.to_string()),
            })
        })();
        match check {
            Ok(Phase::Checking) => pending.finish(ctx, root),
            Ok(phase @ Phase::Kept(_)) => {
                pending.restore(root)?;
                pending.commit(ctx, root, phase)
            }
            Ok(Phase::Removing) => pending.commit(ctx, root, Phase::Removing),
            Err(error) => {
                if let Err(restore) = pending.finish(ctx, root) {
                    eprintln!("cm run: cleanup: cannot restore clone: {restore}");
                }
                Err(error)
            }
        }
    }

    fn verify(&self, dir: &Path) -> Result<(), Error> {
        let now = ClaimFile::read(dir)?;
        let file = &self.file;
        if now.launch != file.launch
            || now.claim != file.claim
            || now.generation != file.generation
            || now.epoch != file.epoch
            || now.lane != file.lane
            || now.card != file.card
            || now.owner != file.owner
        {
            return Err(Error::Stale(format!("claim changed in {}", dir.display())));
        }
        // The descriptor can remain locked even if its name was removed or replaced.
        let path = &self.path;
        let held = self.log.metadata().map_err(|e| Error::io(path, e))?;
        let named = path.symlink_metadata().map_err(|e| Error::io(path, e))?;
        if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
            return Err(Error::Stale(format!(
                "{} changed during cleanup",
                path.display()
            )));
        }
        Ok(())
    }
}

/// A complete listing must include our own open directory lock. An empty
/// answer, warning or failed walk is never permission to remove the clone.
fn alone(dir: &Path, guard: &fs::File) -> Result<bool, Error> {
    let command = format!("lsof +D {}", dir.display());
    let out = Spec::new("lsof")
        .args(["-nP", "-Fpf", "+D"])
        .arg(dir)
        .start(&command, Mode::run(Class::Probe))?;
    // macOS lsof also exits 1 when any entry under +D has no users, even
    // when it found the guard. Require the exact positive answer below.
    if !matches!(out.status.code(), Some(0 | 1)) || !out.stderr.is_empty() || out.stdout.is_empty()
    {
        return Err(Error::Tool {
            command,
            why: format!(
                "cannot verify open files ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim_end()
            ),
        });
    }
    let ours = format!("p{}\nf{}\n", std::process::id(), guard.as_raw_fd());
    Ok(out.stdout == ours.as_bytes())
}

fn exclusive(dir: &Path) -> Result<Option<fs::File>, Error> {
    let file = fs::File::open(dir).map_err(|e| Error::io(dir, e))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(e)) => Err(Error::io(dir, e)),
    }
}

fn launch_log(logs: &[PathBuf], file: &ClaimFile) -> Result<Option<PathBuf>, Error> {
    let mut found = None;
    for dir in logs {
        let path = log_path(dir, &file.launch);
        if !real(&path, fs::Metadata::is_file)? {
            continue;
        }
        if file.owner.is_none() {
            // For older clones only a setup outcome beside the log distinguishes
            // loop work from a manual launch using the same folder layout.
            let status = setup::path(dir, &file.launch);
            if !real(&status, fs::Metadata::is_file)?
                || !matches!(
                    setup::read::<Outcome>(&status)?,
                    Some((
                        _,
                        Outcome::Ready
                            | Outcome::Failed {
                                stage: Stage::AfterClaim,
                                ..
                            }
                    ))
                )
            {
                continue;
            }
        }
        let path = path.canonicalize().map_err(|e| Error::io(&path, e))?;
        if found.as_ref().is_some_and(|old| old != &path) {
            return Err(Error::Input(format!(
                "multiple launch logs for {}",
                file.launch
            )));
        }
        found = Some(path);
    }
    Ok(found)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Checking,
    Removing,
    Kept(String),
}

/// The record lives beside the clone. Neither a partial recursive unlink nor
/// the last unlink can erase the identity or the still-pending output line.
#[derive(Serialize, Deserialize)]
struct Pending {
    epoch: Id,
    lane: Id,
    launch: Id,
    card: String,
    dev: u64,
    ino: u64,
    phase: Phase,
}

impl Pending {
    fn record(&self, root: &Path) -> PathBuf {
        root.join(format!(".cm-cleanup-{}.json", self.launch))
    }

    fn staged(&self, root: &Path) -> PathBuf {
        root.join(format!(".cm-removing-{}", self.launch))
    }

    fn verify(&self, dir: &Path) -> Result<(), Error> {
        let meta = dir.symlink_metadata().map_err(|e| Error::io(dir, e))?;
        if !meta.is_dir() || (meta.dev(), meta.ino()) != (self.dev, self.ino) {
            return Err(Error::Stale(format!(
                "{} changed during cleanup",
                dir.display()
            )));
        }
        Ok(())
    }

    fn restore(&self, root: &Path) -> Result<(), Error> {
        let staged = self.staged(root);
        if real(&staged, |_| true)? {
            self.verify(&staged)?;
            let original = root.join(self.launch.as_str());
            if real(&original, |_| true)? {
                return Err(Error::Stale(format!(
                    "{} already exists",
                    original.display()
                )));
            }
            fs::rename(&staged, &original).map_err(|e| Error::io(&staged, e))?;
        }
        Ok(())
    }

    fn notice(&self, root: &Path) -> PathBuf {
        root.join(self.launch.as_str()).join(".cm/cleanup-notified")
    }

    fn notified(&self, root: &Path) -> Result<bool, Error> {
        // An empty file from an older pass may predate the actual warning.
        real(&self.notice(root), |meta| meta.is_file() && meta.len() > 0)
    }

    fn commit(mut self, ctx: &Ctx, root: &Path, phase: Phase) -> Result<(), Error> {
        self.phase = phase;
        setup::write(&self.record(root), &self)?;
        if matches!(self.phase, Phase::Removing) {
            // Unlink the claim first, while we still hold both locks. Until
            // that point a restart can put the whole clone back and check it
            // for writes made after the interrupted pass lost its locks.
            let staged = self.staged(root);
            self.verify(&staged)?;
            if !real(&staged.join(".cm"), fs::Metadata::is_dir)? {
                return Err(Error::Stale(format!(
                    "{} lost its .cm directory",
                    staged.display()
                )));
            }
            let claim = staged.join(worktree::CLAIM);
            fs::remove_file(&claim).map_err(|e| Error::io(&claim, e))?;
        }
        self.finish(ctx, root)
    }

    fn resume(self, ctx: &Ctx, root: &Path) -> Result<(), Error> {
        if matches!(self.phase, Phase::Removing)
            && real(&self.staged(root).join(worktree::CLAIM), |_| true)?
        {
            return self.commit(ctx, root, Phase::Checking);
        }
        self.finish(ctx, root)
    }

    fn finish(&self, ctx: &Ctx, root: &Path) -> Result<(), Error> {
        let Self {
            lane, launch, card, ..
        } = self;
        match &self.phase {
            Phase::Checking => self.restore(root)?,
            Phase::Removing => {
                let staged = self.staged(root);
                if real(&staged, |_| true)? {
                    self.verify(&staged)?;
                    fs::remove_dir_all(&staged).map_err(|e| Error::io(&staged, e))?;
                }
                let line = if ctx.json {
                    serde_json::json!({"removed":true,"lane":lane,"launch":launch,"card":card})
                        .to_string()
                } else {
                    format!("removed lane={lane} launch={launch} card={card}")
                };
                writeln!(std::io::stdout(), "{line}")
                    .map_err(|e| Error::io(Path::new("stdout"), e))?;
            }
            Phase::Kept(reason) => {
                let original = root.join(launch.as_str());
                self.verify(&original)?;
                if !self.notified(root)? {
                    writeln!(
                        std::io::stderr(),
                        "cm run: kept lane={lane} launch={launch} card={card}: {reason}"
                    )
                    .map_err(|e| Error::io(Path::new("stderr"), e))?;
                    setup::write(&self.notice(root), &true)?;
                }
            }
        }
        let record = self.record(root);
        fs::remove_file(&record).map_err(|e| Error::io(&record, e))
    }
}

fn recover(
    ctx: &Ctx,
    root: &Path,
    epoch: &Id,
    lane: &str,
    failed: &impl Fn(Error),
) -> Result<(), Error> {
    for entry in fs::read_dir(root).map_err(|e| Error::io(root, e))? {
        let entry = entry.map_err(|e| Error::io(root, e))?;
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if !name.starts_with(b".cm-cleanup-") || !name.ends_with(b".json") {
            continue;
        }
        let path = entry.path();
        if real(&path, fs::Metadata::is_file)? {
            match setup::read::<Pending>(&path) {
                Ok(Some((_, pending)))
                    if pending.epoch == *epoch
                        && same(pending.lane.as_str(), lane)
                        && pending.record(root) == path =>
                {
                    if let Err(error) = pending.resume(ctx, root) {
                        failed(error);
                    }
                }
                Err(error) => failed(error),
                _ => {}
            }
        }
    }
    Ok(())
}
