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

use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::signal::unix::{SignalKind, signal};

use super::Interrupt;
use super::cleanup::Cleaner;
use super::named::{hold_pass, lock_file};
use super::release::Version;
use super::wake::Wake;
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::git::{self, Oid};
use crate::id::Id;
use crate::run::LoopInputs;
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
pub(super) fn running() -> Result<Version, Error> {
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
    let file = std::env::current_exe();
    #[cfg(debug_assertions)]
    let file = std::env::var_os("CM_RUN_FILE").map_or(file, |file| Ok(PathBuf::from(file)));
    file.and_then(|path| path.canonicalize())
        .map_err(|e| Error::Input(format!("cannot find cm: {e}")))
}

/// The version Homebrew installed `file` as, which its keg's path gives:
/// `Cellar/cm/<version>/bin/cm`, or `<version>_<n>` for a rebuild. None for any other file.
fn installed_as(file: &Path) -> Option<Version> {
    let keg = file.parent()?.parent()?;
    let name = keg.file_name()?.to_str()?;
    keg.parent()?
        .ends_with("Cellar/cm")
        .then(|| Version::parse(name.split('_').next()?))?
}

/// This loop's arguments for another cm, always with its epoch, lane table, settings and
/// interval. The defaults can change in the user's config while the loop runs, and its folder
/// belongs to the epoch it started with. A command line this cm refused has no `inputs`: the
/// version gone back to resolves what it leaves out.
fn arguments(epoch: &Id, inputs: Option<&LoopInputs>) -> Vec<OsString> {
    let mut args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let given = |args: &[OsString], flag: &str| {
        args.iter().any(|arg| {
            let rest = arg.as_encoded_bytes().strip_prefix(flag.as_bytes());
            rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(b"="))
        })
    };
    if !given(&args, "--epoch") {
        args.splice(0..0, ["--epoch".into(), epoch.as_str().into()]);
    }
    if let Some(inputs) = inputs {
        for (flag, value) in [
            ("--every", OsString::from(inputs.every.to_string())),
            ("--lanes", inputs.lanes.clone().into()),
            ("--settings", inputs.settings.clone().into()),
        ] {
            if !given(&args, flag) {
                args.extend([flag.into(), value]);
            }
        }
    }
    args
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
    /// Only a live upgrade that saved its sweep can use the refresh folder's copy.
    #[serde(default)]
    cleanup: bool,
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

    /// Replaces this process with the slot's cm and these arguments. Returns only on failure.
    fn exec(&self, args: &[OsString]) -> Error {
        let text = match serde_json::to_string(self) {
            Ok(text) => text,
            Err(error) => return Error::Input(format!("passing {HANDOFF}: {error}")),
        };
        let cause = Spec::new(&self.cm).args(args).env(HANDOFF, text).exec();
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
    _lock: FileLock,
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

    /// None on a first start. An error, a version recorded whose file is gone too, says that
    /// some version worked here and this loop cannot go back to it.
    fn read(home: &Path) -> Result<Option<Self>, Error> {
        let path = Self::path(home);
        let text = match fs::read(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(&path, e)),
        };
        let working: Self =
            serde_json::from_slice(&text).map_err(|e| Error::io(&path, e.into()))?;
        fs::metadata(&working.cm).map_err(|e| Error::io(&working.cm, e))?;
        Ok(Some(working))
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
            cleanup: false,
            kept: held.map(|held| Kept {
                key: held.key(),
                why: held.to_string(),
            }),
        }
    }
}

/// The file this loop's workers start from, and with `refresh` the duty that replaces it.
/// None once interrupted, or told to drain.
pub(super) async fn start(
    dir: &Path,
    epoch: &Id,
    inputs: &LoopInputs,
    refresh: bool,
    interrupt: &mut Interrupt,
    cleanup: &mut Cleaner,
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
    let args = arguments(epoch, Some(inputs));
    if let Some(handoff) = Handoff::received() {
        if handoff.cleanup {
            *cleanup = Cleaner::resume(&hold.home);
        }
        let cm = handoff.cm.clone();
        return Ok(Some((cm, Some(Refresh::new(handoff, hold, args)?))));
    }
    let source = own_file()?;
    let [a, b] = slots(&hold.home);
    let running = running()?;
    let (working, first) = match Working::read(&hold.home) {
        Ok(Some(working)) if working.runs(running) => {
            if interrupt.halted().await {
                return Ok(None);
            }
            return Err(working.handoff(None).exec(&args));
        }
        Ok(working) => {
            let first = working.is_none();
            (working, first)
        }
        Err(error) => {
            tracing::warn!("cm run: reading the last version that worked: {error}");
            (None, false)
        }
    };
    let next = match &working {
        Some(working) if working.cm == a => b,
        _ => a,
    };
    // A refresh refuses a release under the version Homebrew installed it as, and so does this.
    let version = installed_as(&source).unwrap_or(running);
    let (from, slot, with) = (source.clone(), next.clone(), args.clone());
    let fitted = cancellable(interrupt, move |cancelled| {
        let part = place(&from, &slot, Take::Copy).map_err(Unfit::Copy)?;
        // A first start has nothing to go back to, and refuses for itself.
        if !first {
            check(&part, version, &with, cancelled)?;
        }
        fs::rename(&part, &slot).map_err(|e| Unfit::Copy(Error::io(&slot, e)))
    })
    .await?;
    // It has started nothing yet, so a drain is over as it begins.
    if interrupt.halted().await {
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
                cleanup: false,
                kept: None,
            }
            .exec(&args);
            Held::Handoff { version, why }
        }
        Err(why) => Held::Candidate { version, why },
    };
    Err(match working {
        Some(working) => working.handoff(Some(&held)).exec(&args),
        None => Error::Input(held.to_string()),
    })
}

/// A release that refuses an argument never reaches [`start`]. This goes back to the version
/// that last worked here, and returns if there is none or it is this one.
pub(super) fn refused_arguments(dir: &Path, epoch: &Id, refused: &str) -> Result<(), Error> {
    // The version gone back to can refuse them too.
    if handed_over() || !Hold::path(dir).is_dir() {
        return Ok(());
    }
    // Another loop runs, so nothing takes this one's place.
    let Some(hold) = Hold::take(dir)? else {
        return Ok(());
    };
    let version = running()?;
    match Working::read(&hold.home)? {
        Some(working) if !working.runs(version) => {
            let why = Unfit::Start(Error::Tool {
                command: START_CHECK.to_owned(),
                why: refusal(refused),
            });
            Err(working
                .handoff(Some(&Held::Candidate { version, why }))
                .exec(&arguments(epoch, None)))
        }
        _ => Ok(()),
    }
}

/// Runs `work` off the loop's thread. An interrupt or a drain stops the tool it runs, and this
/// returns once that is reaped.
async fn cancellable<T: Send + 'static>(
    interrupt: &mut Interrupt,
    work: impl FnOnce(&AtomicBool) -> T + Send + 'static,
) -> Result<T, Error> {
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let mut work = tokio::task::spawn_blocking(move || work(&flag));
    let done = tokio::select! {
        biased;
        _ = interrupt.rest(Duration::MAX) => {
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
    let _lock = FileLock::lock(lock).map_err(|e| Error::io(&loops.join("lock"), e))?;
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
    /// What every cm that replaces this one starts with.
    args: Vec<OsString>,
    cm: PathBuf,
    /// The file the running slot was copied from.
    source: PathBuf,
    /// Whether `working.json` names this version.
    recorded: bool,
    /// When the last refresh ended. The clock never goes back.
    refreshed: Option<Instant>,
    /// Already checked. A deploy turn still needs this process to record its answer.
    waiting: Option<Candidate>,
    held: Option<String>,
    locked: bool,
}

impl Refresh {
    fn new(handoff: Handoff, hold: Hold, args: Vec<OsString>) -> Result<Self, Error> {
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
            args,
            cm,
            source,
            recorded: false,
            refreshed: refreshed.then(Instant::now),
            waiting: None,
            held: kept.as_ref().map(|kept| kept.key.clone()),
            locked: false,
        };
        // A handoff leaves the previous process's workers to this one.
        if let Err(cause) = spawn::reap_detached() {
            tracing::warn!("cm run: reaping agents: {cause}");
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

    /// Refreshes if it is time. True once interrupted. A drain refreshes nothing.
    pub(super) async fn between_passes(
        &mut self,
        interrupt: &mut Interrupt,
        began: Instant,
        minimum: Duration,
        cleanup: &mut Cleaner,
        rounds: &mut super::rounds::Rounds,
    ) -> bool {
        if interrupt.wait(Duration::ZERO).await {
            return true;
        }
        if let Err(held) = self.record() {
            // The other slot can hold the version recorded, so nothing is copied over it.
            self.keep(&held);
        } else if !interrupt.draining() && (self.waiting.is_some() || self.due()) {
            let found = if let Some(candidate) = self.waiting.take() {
                Ok(candidate)
            } else {
                let (version, next, args) = (self.version, self.next(), self.args.clone());
                let found = cancellable(interrupt, move |flag| {
                    candidate(version, &next, &args, flag)
                })
                .await
                .unwrap_or_else(|why| {
                    Err(Held::Homebrew {
                        command: "task",
                        why,
                    })
                });
                self.refreshed = Some(Instant::now());
                found
            };
            // The replacement starts a pass immediately. Observe the same floor
            // before exec and let a signal win over the handoff.
            // Leave the round that can record a previous turn running.
            // A round we stop may itself just have sent the request.
            if found.is_ok() && !rounds.unheard() {
                rounds.stop().await;
            }
            if rounds.unheard()
                && let Ok(candidate) = found
            {
                self.waiting = Some(candidate);
                return false;
            }
            let wait = if found.is_ok() {
                cleanup.stop().await;
                super::rounds::reap_tools().await;
                minimum.saturating_sub(began.elapsed())
            } else {
                Duration::ZERO
            };
            if interrupt.rest(wait).await {
                if let Err(held) = found {
                    tracing::debug!("cm run: refresh interrupted: {held}");
                }
                return true;
            }
            if interrupt.draining() {
                if let Err(held) = found {
                    tracing::debug!("cm run: refresh stopped by the drain: {held}");
                }
                return false;
            }
            let held = match found {
                Ok(candidate) => self.hand_over(candidate, cleanup),
                Err(held) => held,
            };
            self.keep(&held);
        }
        false
    }

    /// Returns only if the candidate could not start.
    fn hand_over(&self, candidate: Candidate, cleanup: &Cleaner) -> Held {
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
            cleanup: cleanup.save(&self.hold.home),
            kept: None,
        }
        .exec(&self.args);
        Held::Handoff { version, why }
    }
}

impl fmt::Display for Refresh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let source = self.source.display();
        write!(f, "cm {} ({REVISION}) from {source}", self.version)
    }
}

/// A worker exit ends the wait. A stray SIGCHLD from a tool does not.
pub(super) async fn idle(interrupt: &mut Interrupt, duration: Duration) -> Wake {
    let wait = interrupt.rest(duration);
    tokio::pin!(wait);
    // Register before draining exits, including those during exec.
    let mut tools = spawn::tools();
    let mut children = signal(SignalKind::child());
    loop {
        match spawn::reap_detached() {
            Ok(workers) if workers.ended => return Wake::Exit,
            Ok(_) => {}
            Err(cause) => {
                tracing::warn!("cm run: reaping agents: {cause}");
                wait.await;
                return Wake::Timer;
            }
        }
        let children = match &mut children {
            Err(cause) => {
                tracing::warn!("cm run: listening for agent exits: {cause}");
                wait.await;
                return Wake::Timer;
            }
            Ok(children) => children,
        };
        tokio::select! {
            _ = &mut wait => return Wake::Timer,
            _ = children.recv() => {}
            _ = tools.changed() => {}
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

fn candidate(
    running: Version,
    next: &Path,
    args: &[OsString],
    cancelled: &AtomicBool,
) -> Result<Candidate, Held> {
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
    let commit = check(&part, version, args, cancelled).map_err(unfit)?;
    fs::rename(&part, next).map_err(|e| unfit(Unfit::Copy(Error::io(next, e))))?;
    Ok(Candidate {
        version,
        commit,
        source,
    })
}

/// What a release must pass before a loop runs it, at a refresh and at a restart: it is the
/// version Homebrew says and names its commit, and it takes the live API and this loop's own
/// arguments, settings and lanes. A release that refused one of those would exit after it had
/// replaced the loop, or hold every lane.
fn check(
    cm: &Path,
    version: Version,
    args: &[OsString],
    cancelled: &AtomicBool,
) -> Result<Oid, Unfit> {
    let commit = commit(cm, version, cancelled).map_err(Unfit::Version)?;
    api_check(cm, cancelled).map_err(Unfit::Api)?;
    start_check(cm, args, cancelled).map_err(Unfit::Start)?;
    Ok(commit)
}

/// The copy's commit, once it reports the version Homebrew gives.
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
fn start_check(cm: &Path, args: &[OsString], cancelled: &AtomicBool) -> Result<(), Error> {
    let output = Spec::new(cm).args(args).arg("--check").start_until(
        START_CHECK,
        Mode::run(Class::Probe),
        cancelled,
    )?;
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
