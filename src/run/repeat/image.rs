//! The file a loop's workers start from, and its move to a newer release from Homebrew.
//!
//! Homebrew's path can hold another version from one worker to the next, and `brew cleanup`
//! deletes the old one. So each loop keeps its own copy of cm in its own folder,
//! `<state>/<epoch>/loops/<n>`, and starts every worker from it.
//!
//! An epoch's one loop with `--refresh-from-brew` runs from its copy too. Its folder is always
//! `loops/refresh`, and it has two slots: a handoff fills the slot not in use, then replaces
//! the process. A worker already running keeps the file it started from. A file lock says which
//! process has the folder. Exec and exit let go of it and workers do not inherit it.
//!
//! A release takes a slot's name only once it passed every check, and `working.json` names the
//! last one that finished a pass here. A restart starts from the file it was launched as, which
//! Homebrew may have moved to a release this loop refused or never tried, so it checks that one
//! first and goes back to the last that worked if it is refused.

use std::fmt;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::signal::unix::{SignalKind, signal};

use super::Interrupt;
use super::named::{hold_pass, lock_file};
use super::release::Version;
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::Id;
use crate::spawn::{self, Class, Mode, Spec};

const FORMULA: &str = "dekopon-agents/tap/cm";
const REVISION: &str = env!("CM_BUILD_REVISION");
const START_CHECK: &str = "cm run --loop --check";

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

/// The file this process was started from. A debug build reads `CM_RUN_FILE`, so a test's
/// release can be a script.
fn own_file() -> Result<PathBuf, Error> {
    #[cfg(debug_assertions)]
    if let Some(file) = std::env::var_os("CM_RUN_FILE") {
        return Ok(PathBuf::from(file));
    }
    std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|e| Error::Input(format!("cannot find cm: {e}")))
}

/// What a loop tells the process that replaces it. That one can be an older release, so a
/// later version may add fields and must keep these.
#[derive(Deserialize, Serialize)]
struct Handoff {
    /// The loop's process id, so a process that only inherits the variable ignores it.
    pid: u32,
    /// The slot it runs from.
    cm: PathBuf,
    /// The file that slot was copied from.
    source: PathBuf,
    /// Whether a refresh just ended, so a handoff does not bring the next one forward.
    refreshed: bool,
    /// Why a restart went back to this version.
    kept: Option<Kept>,
}

#[derive(Deserialize, Serialize)]
struct Kept {
    key: String,
    why: String,
}

impl Handoff {
    fn received() -> Option<Self> {
        let text = std::env::var(HANDOFF).ok()?;
        match serde_json::from_str::<Self>(&text) {
            Ok(handoff) => (handoff.pid == std::process::id()).then_some(handoff),
            Err(error) => {
                // Another version wrote it. Start again from this file, as a restart does.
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

/// Whether this process is a loop's own copy, started by the loop.
pub(super) fn handed_over() -> bool {
    Handoff::received().is_some()
}

/// The folder of the epoch's loop that refreshes, held by this process.
struct Hold {
    home: PathBuf,
    /// Held until this is dropped or the process is replaced.
    _lock: File,
}

impl Hold {
    fn path(dir: &Path) -> PathBuf {
        dir.join("loops/refresh")
    }

    /// None while another process has it.
    fn take(dir: &Path) -> Result<Option<Self>, Error> {
        let home = Self::path(dir);
        let Some(lock) = hold_pass(&home, "lock")? else {
            return Ok(None);
        };
        let home = home.canonicalize().map_err(|e| Error::io(&home, e))?;
        Ok(Some(Self { home, _lock: lock }))
    }
}

/// The last version that finished a pass in this folder, as `working.json` keeps it. A later
/// version must still read it, or it could not go back.
#[derive(Deserialize, Serialize)]
struct Working {
    cm: PathBuf,
    source: PathBuf,
    version: Version,
    revision: String,
}

impl Working {
    fn path(home: &Path) -> PathBuf {
        home.join("working.json")
    }

    /// None on a first start. A record that cannot be read is no reason to stop the loop.
    fn read(home: &Path) -> Option<Self> {
        let path = Self::path(home);
        let read = match fs::read(&path) {
            Ok(text) => serde_json::from_slice::<Self>(&text).map_err(Into::into),
            Err(e) if e.kind() == ErrorKind::NotFound => return None,
            Err(e) => Err(e),
        };
        match read {
            Ok(working) => working.cm.is_file().then_some(working),
            Err(error) => {
                tracing::warn!("cm run: reading {}: {error}", path.display());
                None
            }
        }
    }

    fn write(&self, home: &Path) -> Result<(), Error> {
        crate::setup::write(&Self::path(home), self)
    }

    fn runs(&self, version: Version) -> bool {
        self.version == version && self.revision == REVISION
    }

    fn handoff(self, held: Option<&Held>) -> Handoff {
        Handoff {
            pid: std::process::id(),
            cm: self.cm,
            source: self.source,
            refreshed: false,
            kept: held.map(|held| Kept {
                key: held.key(),
                why: held.to_string(),
            }),
        }
    }
}

/// The file this loop's workers start from, and with `refresh` the duty that replaces it.
/// None once interrupted.
pub(super) async fn start(
    dir: &Path,
    epoch: &Id,
    refresh: bool,
    interrupt: &mut Interrupt,
) -> Result<Option<(PathBuf, Option<Refresh>)>, Error> {
    if !refresh {
        // This loop runs whatever it was started as, so it needs one slot and no record.
        let [slot, _] = slots(&claim(dir)?);
        let part = place(&own_file()?, &slot, Take::Share)?;
        fs::rename(part, &slot).map_err(|e| Error::io(&slot, e))?;
        return Ok(Some((slot, None)));
    }
    let hold = Hold::take(dir)?.ok_or_else(|| {
        Error::Input(format!(
            "another loop with --refresh-from-brew already runs for {epoch} on this machine: \
             stop it first, or start this one without the option"
        ))
    })?;
    if let Some(handoff) = Handoff::received() {
        let cm = handoff.cm.clone();
        return Ok(Some((cm, Some(Refresh::new(handoff, hold)?))));
    }
    let source = own_file()?;
    let [a, b] = slots(&hold.home);
    let version = running()?;
    let cause = match Working::read(&hold.home) {
        Some(working) if working.runs(version) => {
            if interrupt.wait(Duration::ZERO).await {
                return Ok(None);
            }
            working.handoff(None).exec()
        }
        working => {
            let next = match &working {
                Some(working) if working.cm == a => b,
                _ => a,
            };
            let first = working.is_none();
            let (from, slot) = (source.clone(), next.clone());
            let fitted = cancellable(interrupt, move |cancelled| {
                let part = place(&from, &slot, Take::Copy).map_err(Unfit::Copy)?;
                // A first start has nothing to go back to, and refuses for itself.
                if !first {
                    check(&part, cancelled)?;
                }
                fs::rename(&part, &slot).map_err(|e| Unfit::Copy(Error::io(&slot, e)))
            })
            .await?;
            if interrupt.wait(Duration::ZERO).await {
                return Ok(None);
            }
            let held = match fitted {
                Ok(()) => {
                    if let Some(working) = &working {
                        tracing::info!(
                            "cm run: taking cm {version} ({REVISION}) from {} after cm {} ({})",
                            source.display(),
                            working.version,
                            working.revision
                        );
                    }
                    let why = Handoff {
                        pid: std::process::id(),
                        cm: next,
                        source,
                        refreshed: false,
                        kept: None,
                    }
                    .exec();
                    Held::Handoff { version, why }
                }
                Err(why) => Held::Candidate { version, why },
            };
            match working {
                Some(working) => working.handoff(Some(&held)).exec(),
                None => Error::Input(held.to_string()),
            }
        }
    };
    Err(cause)
}

/// A release that refuses an argument never reaches [`start`]. This goes back to the version
/// that last worked here, and returns if there is none or it is this one.
pub(super) fn refused_arguments(dir: &Path, refused: &str) -> Result<(), Error> {
    // The version gone back to can refuse them too.
    if handed_over() || !Hold::path(dir).is_dir() {
        return Ok(());
    }
    // Another loop runs, so nothing takes this one's place.
    let Some(hold) = Hold::take(dir)? else {
        return Ok(());
    };
    let version = running()?;
    match Working::read(&hold.home) {
        Some(working) if !working.runs(version) => {
            let why = Unfit::Start(Error::Tool {
                command: START_CHECK.to_owned(),
                why: refusal(refused),
            });
            Err(working
                .handoff(Some(&Held::Candidate { version, why }))
                .exec())
        }
        _ => Ok(()),
    }
}

/// Runs `work` off the loop's thread. An interrupt stops the tool it runs, and this returns
/// once that is reaped.
async fn cancellable<T: Send + 'static>(
    interrupt: &mut Interrupt,
    work: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> Result<T, Error> {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut work = tokio::task::spawn_blocking(move || work(&flag));
    let done = tokio::select! {
        biased;
        _ = interrupt.wait(Duration::MAX) => {
            cancel.store(true, Ordering::Relaxed);
            work.await
        }
        done = &mut work => done,
    };
    done.map_err(|cause| Error::Input(format!("the refresh stopped: {cause}")))
}

fn slots(home: &Path) -> [PathBuf; 2] {
    ["a/cm", "b/cm"].map(|slot| home.join(slot))
}

/// A folder for a loop that keeps its version: the first whose owner has exited. The loop that
/// refreshes has its own, see [`Hold`].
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

fn remove(path: &Path) -> Result<(), Error> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io(path, e)),
        _ => Ok(()),
    }
}

/// How a slot takes a file.
#[derive(PartialEq)]
enum Take {
    Copy,
    /// The same file by another name where that is quicker, for a loop that never fills the
    /// slot again. macOS clones a copy, but Linux writes every byte before the first pass.
    Share,
}

/// Puts `source` beside `slot`. The caller renames it into place, so no file some process
/// runs is written, and no release takes the slot's name before it is checked.
fn place(source: &Path, slot: &Path, take: Take) -> Result<PathBuf, Error> {
    let dir = slot
        .parent()
        .ok_or_else(|| Error::Input(format!("{} has no parent", slot.display())))?;
    fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    // Only this loop uses the folder, so a part left here is refused or from one killed.
    let part = slot.with_extension("part");
    remove(&part)?;
    if cfg!(target_os = "linux") && take == Take::Share {
        match fs::hard_link(source, &part) {
            Ok(()) => return Ok(part),
            Err(error) => tracing::debug!("cm run: copying {}: {error}", source.display()),
        }
    }
    fs::copy(source, &part).map_err(|e| Error::io(source, e))?;
    Ok(part)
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
    /// The running version is not recorded, so a restart could not go back to it.
    Record(Error),
}

enum Unfit {
    Copy(Error),
    Version(Error),
    Api(Error),
    Start(Error),
}

impl Held {
    /// What makes two refusals one. A command's own words can differ between tries, so they
    /// are logged once, until the step or the version changes.
    fn key(&self) -> String {
        match self {
            Self::Homebrew { command, .. } => format!("homebrew {command}"),
            Self::Locked => "locked".to_owned(),
            Self::NotInstalled => "not installed".to_owned(),
            Self::Pinned => "pinned".to_owned(),
            Self::NotNewer(version) => format!("not newer {version}"),
            Self::Candidate { version, why } => {
                let step = match why {
                    Unfit::Copy(_) => "copy",
                    Unfit::Version(_) => "version",
                    Unfit::Api(_) => "api",
                    Unfit::Start(_) => "start",
                };
                format!("{step} {version}")
            }
            Self::Handoff { version, .. } => handoff_key(*version),
            Self::Record(_) => "record".to_owned(),
        }
    }
}

fn handoff_key(version: Version) -> String {
    format!("handoff {version}")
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
                let (Unfit::Copy(why) | Unfit::Version(why) | Unfit::Api(why) | Unfit::Start(why)) =
                    why;
                write!(f, "cm {version} is not fit to run: {why}")
            }
            Self::Handoff { version, why } => write!(f, "cm {version} did not start: {why}"),
            Self::Record(why) => write!(f, "it could not be recorded as working: {why}"),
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
    hold: Hold,
    cm: PathBuf,
    /// The file the running slot was copied from.
    source: PathBuf,
    /// Whether `working.json` names this version.
    recorded: bool,
    /// When the last refresh ended. The clock never goes back.
    refreshed: Option<Instant>,
    held: Option<String>,
    locked: bool,
}

impl Refresh {
    fn new(handoff: Handoff, hold: Hold) -> Result<Self, Error> {
        let Handoff {
            cm,
            source,
            refreshed,
            kept,
            ..
        } = handoff;
        let refresh = Self {
            version: running()?,
            hold,
            cm,
            source,
            recorded: false,
            refreshed: refreshed.then(Instant::now),
            held: kept.as_ref().map(|kept| kept.key.clone()),
            locked: false,
        };
        // A handoff leaves the previous process's workers to this one.
        if let Err(cause) = spawn::reap_detached() {
            tracing::warn!("cm run: reaping workers: {cause}");
        }
        tracing::info!(
            "cm run: running {refresh}, copied to {}. {}",
            refresh.cm.display(),
            if refreshed {
                "The handoff is done"
            } else {
                "Homebrew is asked for a newer one after this pass"
            }
        );
        if let Some(Kept { why, .. }) = kept {
            tracing::warn!("cm run: {}", refresh.keeping(&why));
        }
        Ok(refresh)
    }

    fn due(&self) -> bool {
        self.refreshed.is_none_or(|at| at.elapsed() >= interval())
    }

    fn keeping(&self, why: &dyn fmt::Display) -> String {
        format!("keeping {self}: {why}. Trying again at the next refresh")
    }

    /// The slot not in use.
    fn next(&self) -> PathBuf {
        let [a, b] = slots(&self.hold.home);
        if self.cm == a { b } else { a }
    }

    /// A finished pass makes this the version a restart goes back to.
    fn record(&mut self) -> Result<(), Held> {
        if !self.recorded {
            Working {
                cm: self.cm.clone(),
                source: self.source.clone(),
                version: self.version,
                revision: REVISION.to_owned(),
            }
            .write(&self.hold.home)
            .map_err(Held::Record)?;
            self.recorded = true;
        }
        Ok(())
    }

    fn keep(&mut self, held: &Held) {
        // Loops that share Homebrew meet its lock now and then. That is news once, and what
        // stood before it still does.
        let known = match held {
            Held::Locked => std::mem::replace(&mut self.locked, true),
            _ => {
                let key = Some(held.key());
                std::mem::replace(&mut self.held, key.clone()) == key
            }
        };
        if known {
            return;
        }
        let line = format!("cm run: {}", self.keeping(held));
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
        if let Err(held) = self.record() {
            // The other slot can hold the version recorded, so nothing is copied over it.
            self.keep(&held);
        } else if self.due() {
            let (version, next) = (self.version, self.next());
            let found = cancellable(interrupt, move |flag| candidate(version, &next, flag))
                .await
                .unwrap_or_else(|why| {
                    Err(Held::Homebrew {
                        command: "task",
                        why,
                    })
                });
            self.refreshed = Some(Instant::now());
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

    /// Returns only if the candidate could not start.
    fn hand_over(&self, candidate: Candidate) -> Held {
        let Candidate {
            version,
            commit,
            source,
        } = candidate;
        if self.held.as_ref() != Some(&handoff_key(version)) {
            tracing::info!(
                "cm run: handing over from {self} to cm {version} (commit {commit}) from {}",
                source.display()
            );
        }
        let why = Handoff {
            pid: std::process::id(),
            cm: self.next(),
            source,
            refreshed: true,
            kept: None,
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
    let part = place(&source, next, Take::Copy).map_err(|e| unfit(Unfit::Copy(e)))?;
    let commit = commit(&part, version, cancelled).map_err(|e| unfit(Unfit::Version(e)))?;
    check(&part, cancelled).map_err(unfit)?;
    fs::rename(&part, next).map_err(|e| unfit(Unfit::Copy(Error::io(next, e))))?;
    Ok(Candidate {
        version,
        commit,
        source,
    })
}

/// What a release must pass before a loop runs it: the live API, and this loop's own
/// arguments, settings and lanes. A release that refused one of those would exit after it had
/// replaced the loop, or hold every lane.
fn check(cm: &Path, cancelled: &AtomicBool) -> Result<(), Unfit> {
    api_check(cm, cancelled).map_err(Unfit::Api)?;
    start_check(cm, cancelled).map_err(Unfit::Start)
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

/// Every later release must keep `--check`, or no loop takes it.
fn start_check(cm: &Path, cancelled: &AtomicBool) -> Result<(), Error> {
    let output = Spec::new(cm)
        .args(std::env::args_os().skip(1))
        .arg("--check")
        .start_until(START_CHECK, Mode::run(Class::Probe), cancelled)?;
    if output.status.success() {
        return Ok(());
    }
    Err(Error::Tool {
        command: START_CHECK.to_owned(),
        why: format!("{} ({})", refusal(&git::stderr(&output)), output.status),
    })
}

/// The refusal in what cm wrote to stderr, on one line, without the usage clap adds.
fn refusal(stderr: &str) -> String {
    let said = |line: &&str| line.starts_with("cm: ") || line.starts_with("error: ");
    let mut lines = stderr.lines().skip_while(|line| !said(line)).peekable();
    if lines.peek().is_none() {
        return stderr.lines().last().unwrap_or_default().to_owned();
    }
    let text = lines
        .take_while(|line| !line.trim().is_empty())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    let text = text.strip_prefix("cm: ").unwrap_or(&text);
    text.strip_prefix("error: ").unwrap_or(text).to_owned()
}
