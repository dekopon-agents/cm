//! The file a loop's workers start from, and its move to a newer release from Homebrew.
//!
//! Homebrew's path can hold another version from one worker to the next, and `brew cleanup`
//! deletes the old one. So each loop keeps its own copy of cm in its own folder,
//! `<state>/<epoch>/loops/<n>`, and starts every worker from it. With `--refresh-from-brew`
//! the loop runs from that copy too, and there are two slots: a handoff fills the slot not
//! in use, then replaces the process. A worker already running keeps the file it started from.

use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::mem::{Discriminant, discriminant};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::signal::unix::{SignalKind, signal};

use super::Interrupt;
use super::named::lock_file;
use super::release::Version;
use crate::error::Error;
use crate::git::{self, Oid};
use crate::spawn::{self, Class, Mode, Spec};

const FORMULA: &str = "dekopon-agents/tap/cm";
const REVISION: &str = env!("CM_BUILD_REVISION");

/// Carries a [`Handoff`] over exec, which keeps the environment and the process id.
const HANDOFF: &str = "CM_RUN_HANDOFF";

/// How long between one refresh's end and the next refresh. Only a debug build, which the
/// tests run, reads `CM_REFRESH_MS`.
fn interval() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CM_REFRESH_MS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(10 * 60)
}

/// How long Homebrew has for anything but the upgrade. No worker starts while it runs, so a
/// Homebrew that hangs must not hold the loop for long. A debug build reads `CM_BREW_MS`.
fn patience() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CM_BREW_MS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(2 * 60)
}

/// The version this loop runs. A debug build reads `CM_RUN_VERSION`, so one build can stand
/// in for several releases.
fn running() -> Result<Version, Error> {
    #[cfg(debug_assertions)]
    if let Some(version) = std::env::var("CM_RUN_VERSION")
        .ok()
        .and_then(|text| Version::parse(&text))
    {
        return Ok(version);
    }
    let text = crate::api::VERSION;
    Version::parse(text).ok_or_else(|| Error::Input(format!("this cm's version is {text:?}")))
}

/// What a loop tells the process that replaces it.
#[derive(Deserialize, Serialize)]
struct Handoff {
    /// The loop's process id, so a process that only inherits the variable ignores it.
    pid: u32,
    /// The slot it runs from.
    cm: PathBuf,
    /// The file that slot was copied from.
    source: PathBuf,
    /// When the last refresh ended, so a handoff does not bring the next one forward.
    refreshed: Option<SystemTime>,
}

impl Handoff {
    fn received() -> Option<Self> {
        let text = std::env::var(HANDOFF).ok()?;
        match serde_json::from_str::<Self>(&text) {
            Ok(handoff) => (handoff.pid == std::process::id()).then_some(handoff),
            Err(error) => {
                // Another version wrote it. Start again from this file, as a first start does.
                tracing::warn!("cm run: reading {HANDOFF}: {error}");
                None
            }
        }
    }

    /// Replaces this process with the slot's cm and the same arguments. Returns only on failure.
    fn exec(&self) -> Error {
        let text = match serde_json::to_string(self) {
            Ok(text) => text,
            Err(error) => return Error::Input(format!("passing {HANDOFF}: {error}")),
        };
        let cause = Spec::new(&self.cm)
            .args(std::env::args_os().skip(1))
            .env(HANDOFF, text)
            .exec();
        Error::io(&self.cm, cause)
    }
}

/// The file this loop's workers start from, and with `refresh` the duty that replaces it.
pub(super) fn start(dir: &Path, refresh: bool) -> Result<(PathBuf, Option<Refresh>), Error> {
    if refresh && let Some(handoff) = Handoff::received() {
        let cm = handoff.cm.clone();
        return Ok((cm, Some(Refresh::new(handoff)?)));
    }
    let source = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|e| Error::Input(format!("cannot find cm: {e}")))?;
    let cm = slots(&claim(dir)?)[0].clone();
    copy(&source, &cm)?;
    if !refresh {
        return Ok((cm, None));
    }
    Err(Handoff {
        pid: std::process::id(),
        cm,
        source,
        refreshed: None,
    }
    .exec())
}

fn slots(home: &Path) -> [PathBuf; 2] {
    ["a/cm", "b/cm"].map(|slot| home.join(slot))
}

/// A folder no other running loop uses: the first whose owner has exited. Exec keeps the
/// process id, so a loop keeps its folder through a handoff.
fn claim(dir: &Path) -> Result<PathBuf, Error> {
    let loops = dir.join("loops");
    let lock = lock_file(&loops, "lock")?;
    lock.lock().map_err(|e| Error::io(&loops.join("lock"), e))?;
    let loops = loops.canonicalize().map_err(|e| Error::io(&loops, e))?;
    let own = std::process::id();
    let mut n = 0;
    loop {
        let home = loops.join(n.to_string());
        let owner = home.join("pid");
        let taken = match fs::read_to_string(&owner) {
            Ok(text) => text
                .parse()
                .is_ok_and(|pid: u32| pid != own && spawn::alive(pid)),
            Err(e) if e.kind() == ErrorKind::NotFound => false,
            Err(e) => return Err(Error::io(&owner, e)),
        };
        if !taken {
            fs::create_dir_all(&home).map_err(|e| Error::io(&home, e))?;
            fs::write(&owner, own.to_string()).map_err(|e| Error::io(&owner, e))?;
            return Ok(home);
        }
        n += 1;
    }
}

/// Fills `slot` by rename, never by writing a file some process runs.
fn copy(source: &Path, slot: &Path) -> Result<(), Error> {
    let dir = slot
        .parent()
        .ok_or_else(|| Error::Input(format!("{} has no parent", slot.display())))?;
    fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    // Only this loop uses the folder, so a part left here is from one that was killed.
    let part = slot.with_extension("part");
    match fs::remove_file(&part) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(Error::io(&part, e)),
        _ => {}
    }
    fs::copy(source, &part).map_err(|e| Error::io(source, e))?;
    fs::rename(&part, slot).map_err(|e| Error::io(slot, e))
}

/// Why the running version stays.
enum Held {
    Homebrew {
        command: &'static str,
        why: Error,
    },
    /// Another Homebrew process holds the lock this command takes.
    Locked,
    /// Homebrew has no cm, or has one another formula installed.
    NotInstalled,
    Pinned,
    NotNewer(Version),
    Candidate {
        version: Version,
        why: Unfit,
    },
    Handoff {
        version: Version,
        why: Error,
    },
}

enum Unfit {
    Copy(Error),
    Version(Error),
    Api(Error),
}

/// What makes two refusals one. A command's own words can differ between tries, so they are
/// logged once, until the step or the version changes.
type Key = (Discriminant<Held>, &'static str, Option<Version>);

impl Held {
    fn key(&self) -> Key {
        let (step, version) = match self {
            Self::Homebrew { command, .. } => (*command, None),
            Self::Locked | Self::NotInstalled | Self::Pinned => ("", None),
            Self::NotNewer(version) | Self::Handoff { version, .. } => ("", Some(*version)),
            Self::Candidate { version, why } => (
                match why {
                    Unfit::Copy(_) => "copy",
                    Unfit::Version(_) => "version",
                    Unfit::Api(_) => "api",
                },
                Some(*version),
            ),
        };
        (discriminant(self), step, version)
    }
}

impl fmt::Display for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Homebrew { why, .. } => write!(f, "Homebrew failed: {why}"),
            Self::Locked => f.write_str("another Homebrew process holds its lock"),
            Self::NotInstalled => write!(
                f,
                "Homebrew has no cm from {FORMULA}: run `brew install {FORMULA}`"
            ),
            Self::Pinned => write!(f, "{FORMULA} is pinned: `brew unpin cm` lets it refresh"),
            Self::NotNewer(version) => write!(f, "{FORMULA} has {version}, which is not newer"),
            Self::Candidate { version, why } => {
                let (Unfit::Copy(why) | Unfit::Version(why) | Unfit::Api(why)) = why;
                write!(f, "cm {version} from {FORMULA} is not fit to run: {why}")
            }
            Self::Handoff { version, why } => write!(f, "cm {version} did not start: {why}"),
        }
    }
}

/// A checked release in the slot not in use.
struct Candidate {
    version: Version,
    commit: Oid,
    source: PathBuf,
}

pub(super) struct Refresh {
    version: Version,
    /// The file the running slot was copied from.
    source: PathBuf,
    next: PathBuf,
    refreshed: Option<SystemTime>,
    held: Option<Key>,
    locked: bool,
}

impl Refresh {
    fn new(handoff: Handoff) -> Result<Self, Error> {
        let home = handoff.cm.ancestors().nth(2).unwrap_or(&handoff.cm);
        let [a, b] = slots(home);
        let refresh = Self {
            version: running()?,
            next: if handoff.cm == a { b } else { a },
            source: handoff.source,
            refreshed: handoff.refreshed,
            held: None,
            locked: false,
        };
        // A handoff leaves the previous process's workers to this one.
        if let Err(cause) = spawn::reap_detached() {
            tracing::warn!("cm run: reaping workers: {cause}");
        }
        tracing::info!(
            "cm run: running {refresh}, copied to {}. {}",
            handoff.cm.display(),
            match handoff.refreshed {
                Some(_) => "The handoff is done",
                None => "No candidate yet: Homebrew is asked after this pass",
            }
        );
        Ok(refresh)
    }

    fn due(&self) -> bool {
        // A clock set back gives no age, and must not put the next refresh off.
        self.refreshed
            .is_none_or(|at| at.elapsed().map_or(true, |age| age >= interval()))
    }

    fn keep(&mut self, held: &Held) {
        // Loops that share Homebrew meet its lock now and then. That is news once, and what
        // stood before it still does.
        let known = match held {
            Held::Locked => std::mem::replace(&mut self.locked, true),
            _ => {
                let key = held.key();
                self.held.replace(key) == Some(key)
            }
        };
        if known {
            return;
        }
        let line = format!("cm run: keeping {self}: {held}. Trying again at the next refresh");
        match held {
            Held::NotNewer(_) | Held::Locked => tracing::info!("{line}"),
            _ => tracing::warn!("{line}"),
        }
    }

    /// Refreshes if it is time, then waits out the pass. True once interrupted.
    pub(super) async fn between_passes(
        &mut self,
        interrupt: &mut Interrupt,
        began: Instant,
        every: Duration,
    ) -> bool {
        if interrupt.wait(Duration::ZERO).await {
            return true;
        }
        if self.due() {
            let found = self.find(interrupt).await;
            self.refreshed = Some(SystemTime::now());
            // A signal that came as the search ended still wins over the handoff.
            if interrupt.wait(Duration::ZERO).await {
                if let Err(held) = found {
                    tracing::debug!("cm run: refresh interrupted: {held}");
                }
                return true;
            }
            let held = match found {
                Ok(candidate) => self.hand_over(candidate),
                Err(held) => held,
            };
            self.keep(&held);
        }
        idle(interrupt, every.saturating_sub(began.elapsed())).await
    }

    async fn find(&self, interrupt: &mut Interrupt) -> Result<Candidate, Held> {
        let cancel = Arc::new(AtomicBool::new(false));
        let (flag, version, next) = (cancel.clone(), self.version, self.next.clone());
        let mut search = tokio::task::spawn_blocking(move || candidate(version, &next, &flag));
        let found = tokio::select! {
            biased;
            _ = interrupt.wait(Duration::MAX) => {
                cancel.store(true, Ordering::Relaxed);
                // Wait for the process runner to stop and reap the whole tool group.
                search.await
            }
            found = &mut search => found,
        };
        found.unwrap_or_else(|cause| {
            Err(Held::Homebrew {
                command: "task",
                why: Error::Input(format!("the refresh stopped: {cause}")),
            })
        })
    }

    /// Returns only if the candidate could not start.
    fn hand_over(&self, candidate: Candidate) -> Held {
        let Candidate {
            version,
            commit,
            source,
        } = candidate;
        tracing::info!(
            "cm run: handing over from {self} to cm {version} (commit {commit}) from {}",
            source.display()
        );
        let why = Handoff {
            pid: std::process::id(),
            cm: self.next.clone(),
            source,
            refreshed: self.refreshed,
        }
        .exec();
        Held::Handoff { version, why }
    }
}

impl fmt::Display for Refresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = self.source.display();
        write!(f, "cm {} ({REVISION}) from {source}", self.version)
    }
}

async fn idle(interrupt: &mut Interrupt, duration: Duration) -> bool {
    let wait = interrupt.wait(duration);
    tokio::pin!(wait);
    // Register before draining exits, including those during exec. No
    // command is in flight here, even on cancellation of a refresh.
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

/// Runs Homebrew for this formula alone. `update` also fetches Homebrew itself and its other
/// taps, and nothing here upgrades, checks or cleans up another package.
fn brew(
    command: &'static str,
    args: &[&str],
    bound: Option<Duration>,
    cancelled: &AtomicBool,
) -> Result<String, Held> {
    let shown = format!("brew {command} {}", args.join(" "));
    let failed = |why| Held::Homebrew { command, why };
    let mode = Mode::Run {
        class: Class::Network,
        shorter: bound,
        stdin: None,
    };
    let output = Spec::new("brew")
        .arg(command)
        .args(args)
        .env("HOMEBREW_NO_AUTO_UPDATE", "1")
        .env("HOMEBREW_NO_INSTALL_CLEANUP", "1")
        .env("HOMEBREW_NO_INSTALLED_DEPENDENTS_CHECK", "1")
        .env("HOMEBREW_NO_ENV_HINTS", "1")
        .start_until(shown.trim_end(), mode, cancelled)
        .map_err(|error| failed(error.into()))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = git::stderr(&output);
    // `brew update` has one lock and each formula another. Neither waits.
    if stderr.contains("process is already running") || stderr.contains("has already locked") {
        tracing::debug!("cm run: {shown}: {stderr}");
        return Err(Held::Locked);
    }
    Err(failed(Error::Tool {
        command: shown.trim_end().to_owned(),
        why: format!("{}: {stderr}", output.status),
    }))
}

/// `brew info --json=v2`, the part read here. Homebrew counts only what this tap's formula
/// installed, so another formula's `cm` leaves `installed` empty.
#[derive(Deserialize)]
struct Info {
    formulae: Vec<Formula>,
}

#[derive(Deserialize)]
struct Formula {
    versions: Versions,
    installed: Vec<serde::de::IgnoredAny>,
    pinned: bool,
    outdated: bool,
}

#[derive(Deserialize)]
struct Versions {
    stable: String,
}

/// The formula's version and whether Homebrew has yet to install it.
fn read_info(text: &str) -> Result<(Version, bool), Held> {
    let failed = |why| Held::Homebrew {
        command: "info",
        why: Error::Input(format!("brew info {FORMULA}: {why}")),
    };
    let info: Info = serde_json::from_str(text).map_err(|e| failed(e.to_string()))?;
    let [formula] = info.formulae.as_slice() else {
        return Err(failed(format!("{} formulae", info.formulae.len())));
    };
    if formula.installed.is_empty() {
        return Err(Held::NotInstalled);
    }
    if formula.pinned {
        return Err(Held::Pinned);
    }
    let stable = &formula.versions.stable;
    let version =
        Version::parse(stable).ok_or_else(|| failed(format!("{stable:?} is not X.Y.Z")))?;
    Ok((version, formula.outdated))
}

fn candidate(running: Version, next: &Path, cancelled: &AtomicBool) -> Result<Candidate, Held> {
    let bound = Some(patience());
    brew("update", &["--quiet"], bound, cancelled)?;
    let info = brew(
        "info",
        &["--json=v2", "--formula", FORMULA],
        bound,
        cancelled,
    )?;
    let (version, outdated) = read_info(&info)?;
    if version <= running {
        return Err(Held::NotNewer(version));
    }
    if outdated {
        brew("upgrade", &["--formula", FORMULA], None, cancelled)?;
    }
    let prefix = brew("--prefix", &[FORMULA], bound, cancelled)?;
    let installed = Path::new(prefix.trim()).join("bin/cm");
    let unfit = |why| Held::Candidate { version, why };
    let source = installed
        .canonicalize()
        .map_err(|e| unfit(Unfit::Copy(Error::io(&installed, e))))?;
    copy(&source, next).map_err(|e| unfit(Unfit::Copy(e)))?;
    let commit = commit(next, version, cancelled).map_err(|e| unfit(Unfit::Version(e)))?;
    api_check(next, cancelled).map_err(|e| unfit(Unfit::Api(e)))?;
    Ok(Candidate {
        version,
        commit,
        source,
    })
}

/// The copy's commit, once it reports the formula's version.
fn commit(cm: &Path, version: Version, cancelled: &AtomicBool) -> Result<Oid, Error> {
    let output = Spec::new(cm).arg("--version").start_until(
        "cm --version",
        Mode::run(Class::Probe),
        cancelled,
    )?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.trim()
        .strip_prefix(&format!("cm {version} (commit "))
        .and_then(|rest| rest.strip_suffix(')'))
        .filter(|_| output.status.success())
        .and_then(|commit| Oid::parse(commit).ok())
        .ok_or_else(|| Error::Tool {
            command: "cm --version".to_owned(),
            why: format!(
                "expected {version} and a commit, got {:?} ({}) {}",
                text.trim(),
                output.status,
                git::stderr(&output)
            ),
        })
}

/// A client that cannot read what the API it calls sends stops every card it reaches.
fn api_check(cm: &Path, cancelled: &AtomicBool) -> Result<(), Error> {
    let output = Spec::new(cm).args(["api", "check"]).start_until(
        "cm api check",
        Mode::run(Class::Probe),
        cancelled,
    )?;
    if output.status.success() {
        return Ok(());
    }
    let stderr = git::stderr(&output);
    let reason = stderr.lines().last().unwrap_or_default();
    Err(Error::Tool {
        command: "cm api check".to_owned(),
        why: format!(
            "{} ({})",
            reason.strip_prefix("cm: ").unwrap_or(reason),
            output.status
        ),
    })
}
