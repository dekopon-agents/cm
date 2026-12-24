//! The loop and the one-off watchdog read the same per-launch setup outcomes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::api::types::{Logged, VerbWord};
use crate::error::Error;
use crate::id::{Id, same};
use crate::setup::{self, Alert, Outcome, Stage};
use crate::worktree::MERGE;

const HOLD: u32 = 3;
const ALERT: u32 = 10;
const MAX_WAIT: Duration = Duration::from_secs(10 * 60);

pub(super) enum Launch {
    Worker,
    SetupFailed { at: SystemTime, outcome: Outcome },
}

struct Start {
    launch: Id,
    lane: String,
    source: Source,
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Event(u64),
    Confirmed {
        index: usize,
        logs: PathBuf,
        card: String,
    },
}

fn ship_card<'a>(
    claims: &'a super::history::History,
    starts: &'a BTreeMap<String, Start>,
    launch: &str,
) -> Option<&'a str> {
    claims
        .claimed_card(launch)
        .or_else(|| match &starts.get(launch)?.source {
            Source::Confirmed { card, .. } => Some(card),
            Source::Event(_) => None,
        })
}

pub(super) struct History {
    root: PathBuf,
    alerts: PathBuf,
    starts: BTreeMap<String, Start>,
    outcomes: BTreeMap<String, (SystemTime, Outcome)>,
    pending: BTreeMap<String, Vec<PathBuf>>,
    ship_holds: BTreeMap<String, ShipHold>,
    running_ships: BTreeMap<String, PathBuf>,
}

struct ShipHold {
    log: PathBuf,
    at: SystemTime,
}

impl ShipHold {
    fn pending(log: PathBuf, at: SystemTime) -> Option<Self> {
        let marker = log.with_extension("skipped");
        match marker.try_exists() {
            Ok(true) => return None,
            Ok(false) => {}
            Err(error) => {
                super::logging::diagnostic!("cm run: cannot check {}: {error}", marker.display())
            }
        }
        Some(Self { log, at })
    }

    fn skipped(&self) {
        let marker = self.log.with_extension("skipped");
        if let Err(error) = fs::File::create_new(&marker)
            && error.kind() != ErrorKind::AlreadyExists
        {
            tracing::info!("cm run: cannot save {}: {error}", marker.display());
        }
    }
}

impl History {
    pub(super) fn open(epoch: &Id) -> Result<Self, Error> {
        let root = setup::state_dir(epoch)?;
        Ok(Self {
            alerts: Alert::directory(&root)?,
            root,
            starts: BTreeMap::new(),
            outcomes: BTreeMap::new(),
            pending: BTreeMap::new(),
            ship_holds: BTreeMap::new(),
            running_ships: BTreeMap::new(),
        })
    }

    /// Keep the locations readable by a one-off pass and across settings changes.
    pub(super) fn register(&self, lane: &str, logs: &Path) -> Result<(), Error> {
        let dirs = self.lane_dirs(lane)?;
        let target = std::path::absolute(logs).map_err(|e| Error::io(logs, e))?;
        fs::create_dir_all(&dirs).map_err(|e| Error::io(&dirs, e))?;
        let link = dirs.join(crate::git::sha256(target.as_os_str().as_encoded_bytes()));
        match symlink(&target, &link) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(Error::io(&link, error)),
        }
    }

    fn lane_dirs(&self, lane: &str) -> Result<PathBuf, Error> {
        let lane: Id = lane.to_ascii_lowercase().parse().map_err(Error::Input)?;
        Ok(self.root.join("setup-logs").join(lane.as_str()))
    }

    fn directories(&self, lane: &str) -> Result<Vec<PathBuf>, Error> {
        let dirs = self.lane_dirs(lane)?;
        let entries = match fs::read_dir(&dirs) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(Error::io(&dirs, error)),
        };
        entries
            .map(|entry| {
                entry
                    .map(|entry| entry.path())
                    .map_err(|e| Error::io(&dirs, e))
            })
            .collect()
    }

    pub(super) fn recover(&mut self, events: &[Logged]) {
        for event in events.iter().filter(|event| event.verb == VerbWord::Start) {
            let (Some(lane), Some(launch)) = (&event.lane, &event.launch) else {
                continue;
            };
            let key = launch.to_ascii_lowercase();
            if self.starts.contains_key(&key) {
                continue;
            }
            let launch: Id = match launch.parse() {
                Ok(launch) => launch,
                Err(error) => {
                    super::logging::diagnostic!(
                        lane = lane,
                        launch = launch,
                        "cm run: setup of start {}: {error}",
                        event.seq
                    );
                    continue;
                }
            };
            self.starts.insert(
                key,
                Start {
                    launch,
                    lane: lane.clone(),
                    source: Source::Event(event.seq),
                },
            );
        }
    }

    // The API records only the launch. A successor needs its card even if
    // the caller died between sending the start and receiving the reply.
    pub(super) fn save_target(logs: &Path, launch: &Id, card: &str) -> Result<(), Error> {
        fs::create_dir_all(logs).map_err(|e| Error::io(logs, e))?;
        setup::write(&setup::path(logs, launch).with_extension("card"), &card)
    }

    pub(super) fn target(&self, key: &str) -> Option<String> {
        let start = self.starts.get(key)?;
        if let Source::Confirmed { card, .. } = &start.source {
            return Some(card.clone());
        }
        self.logs(start, &mut BTreeMap::new())
            .iter()
            .find_map(|dir| {
                let path = setup::path(dir, &start.launch).with_extension("card");
                match setup::read::<Id>(&path) {
                    Ok(record) => record.map(|(_, id)| id.to_string()),
                    Err(error) => {
                        super::logging::diagnostic!("cm run: cannot read launch target: {error}");
                        None
                    }
                }
            })
    }

    pub(super) fn confirm(&mut self, lane: &str, launch: &Id, logs: &Path, card: &str) {
        self.starts.insert(
            launch.as_str().to_ascii_lowercase(),
            Start {
                launch: launch.clone(),
                lane: lane.to_owned(),
                source: Source::Confirmed {
                    index: self.starts.len(),
                    logs: logs.to_owned(),
                    card: card.to_owned(),
                },
            },
        );
    }

    fn logs<'a>(
        &self,
        start: &'a Start,
        dirs: &'a mut BTreeMap<String, Vec<PathBuf>>,
    ) -> &'a [PathBuf] {
        let Start {
            lane,
            launch,
            source,
        } = start;
        match source {
            Source::Confirmed { logs, .. } => std::slice::from_ref(logs),
            Source::Event(_) => dirs.entry(lane.clone()).or_insert_with(|| {
                self.directories(lane).unwrap_or_else(|error| {
                    super::logging::diagnostic!(
                        lane = lane,
                        launch = launch.as_str(),
                        "cm run: cannot find worktree setup on {lane}: {error}"
                    );
                    Vec::new()
                })
            }),
        }
    }

    pub(super) fn claimed_starts<'a>(
        &'a self,
        claims: &'a super::history::History,
    ) -> impl Iterator<Item = (&'a str, &'a Id, &'a str)> {
        self.starts.iter().filter_map(|(key, start)| {
            Some((
                start.lane.as_str(),
                &start.launch,
                claims.claimed_card(key)?,
            ))
        })
    }

    // After a restart there may be copies in several registered log directories.
    // Require at least one log, and hold every copy through cleanup.
    pub(super) fn lock_logs(&self, lane: &str, launch: &Id) -> Result<Vec<fs::File>, Error> {
        let mut locks = Vec::new();
        for dir in self.directories(lane)? {
            match lock_log(&log_path(&dir, launch)) {
                Ok(Some(file)) => locks.push(file),
                Ok(None) => return Ok(Vec::new()),
                Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(locks)
    }

    pub(super) fn stop_cancelled(&self, claims: &super::history::History) {
        let mut dirs = BTreeMap::new();
        for key in claims.cancelled() {
            let Some(start) = self.starts.get(key) else {
                continue;
            };
            let Start { launch, lane, .. } = start;
            for dir in self.logs(start, &mut dirs) {
                if !worker_running(&log_path(dir, launch), lane, key) {
                    continue;
                }
                let marker = setup::cancellation(&setup::path(dir, launch));
                match fs::File::create_new(&marker) {
                    Ok(_) => {
                        tracing::info!(lane, launch = key, "cm run: stopping cancelled worker")
                    }
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                    Err(error) => tracing::info!(
                        lane,
                        launch = key,
                        "cm run: cannot write {}: {error}",
                        marker.display()
                    ),
                }
            }
        }
    }

    /// Logs the line each merge worker left since the last pass, and takes it, so that no
    /// later pass or loop logs it again.
    pub(super) fn log_merges(&self) {
        let mut dirs = BTreeMap::new();
        for start in (self.starts.values()).filter(|start| same(&start.lane, MERGE)) {
            let launch = start.launch.as_str();
            for dir in self.logs(start, &mut dirs) {
                let path = setup::merge_line(&setup::path(dir, &start.launch));
                let taken = setup::read::<String>(&path).and_then(|line| {
                    let Some((_, line)) = line else {
                        return Ok(());
                    };
                    tracing::info!(lane = MERGE, launch, "cm run: merge: {line}");
                    fs::remove_file(&path).map_err(|error| Error::io(&path, error))
                });
                if let Err(error) = taken {
                    super::logging::diagnostic!(
                        lane = MERGE,
                        launch = launch,
                        "cm run: cannot take a merge worker's line: {error}"
                    );
                }
            }
        }
    }

    pub(super) fn refresh(&mut self) {
        self.pending.clear();
        // A reader has claimed, but only its result can break a blocked streak.
        self.outcomes
            .retain(|_, (_, outcome)| !matches!(outcome, Outcome::Reading));
        // A ship can wait in the queue long after publishing Ready. Its log
        // stays locked until exit, including across a loop restart.
        self.running_ships.retain(|launch, log| {
            // A ship can publish NoQueue while its release is still in flight.
            // Re-read Ready below even while the worker holds the log lock.
            if matches!(self.outcomes.get(launch), Some((_, Outcome::Ready))) {
                self.outcomes.remove(launch);
            }
            worker_running(log, super::SHIP, launch)
        });
        let mut dirs = BTreeMap::new();
        for (key, start) in &self.starts {
            if self.outcomes.contains_key(key) {
                continue;
            }
            let Start { lane, launch, .. } = start;
            let paths = self.logs(start, &mut dirs);
            let mut running = Vec::new();
            let mut exited = None;
            let record = paths.iter().find_map(|dir| {
                // Check liveness first. A worker that exits during this check either
                // published an outcome we can now read or still holds its retry this pass.
                let log = log_path(dir, launch);
                match worker_state(&log, lane, launch.as_str()) {
                    Worker::Running => {
                        if same(lane, super::SHIP) {
                            self.running_ships.insert(key.clone(), log.clone());
                        }
                        running.push(log);
                    }
                    Worker::Exited(at) => exited = exited.max(Some(at)),
                    Worker::Unknown => {}
                }
                read_outcome(&setup::path(dir, launch), lane, launch).map(|record| (dir, record))
            });
            if let Some((dir, mut record)) = record {
                if matches!(record.1, Outcome::Reading) {
                    if running.is_empty() {
                        // It exited without reporting a blocked read.
                        record.1 = Outcome::Ready;
                    } else {
                        self.pending
                            .entry(lane.to_ascii_lowercase())
                            .or_default()
                            .extend(running);
                    }
                }
                if same(lane, super::SHIP)
                    && let (at, Outcome::Failed { reason, .. }) = &record
                    && let Some(hold) = ShipHold::pending(log_path(dir, launch), *at)
                {
                    // Report once on discovery. Another ship can clear the streak
                    // before this read, and the released gate may never return.
                    tracing::info!(
                        lane,
                        launch = launch.as_str(),
                        "cm run: ship setup failed: {reason}"
                    );
                    self.ship_holds.insert(key.clone(), hold);
                }
                if let (_, Outcome::Unlisted { repository }) = &record {
                    tracing::info!(
                        lane,
                        launch = key,
                        "cm run: ship setup failed: {repository} was not listed in [repositories]"
                    );
                }
                self.outcomes.insert(key.clone(), record);
            } else if !running.is_empty() {
                self.pending
                    .entry(lane.to_ascii_lowercase())
                    .or_default()
                    .extend(running);
            } else if let Some(at) = exited
                && !same(lane, super::SHIP)
            {
                // A killed worker or exhausted request can leave only its log.
                // An API claim always takes precedence over this local exit.
                self.outcomes.insert(key.clone(), (at, Outcome::Unclaimed));
            }
        }
    }

    pub(super) fn running_ships(&self) -> usize {
        self.running_ships.len()
    }

    /// Reconsider an unlisted gate once settings cover it. A missing queue
    /// blocks only the gate this process tried, until this named run ends.
    pub(super) fn blocked_ships(
        &self,
        claims: &super::history::History,
        source: super::ship::Source<'_>,
    ) -> BTreeMap<String, String> {
        let (origins, checkout) = match source {
            super::ship::Source::Repositories {
                origins, checkout, ..
            } => (Some(origins), checkout),
            super::ship::Source::Checkout(_) => (None, None),
        };
        let fallback = super::ship::fallback(checkout);
        self.outcomes
            .iter()
            .filter_map(|(launch, (_, outcome))| {
                let reason = match outcome {
                    Outcome::Unlisted { repository }
                        if !origins?.contains_key(&repository.to_ascii_lowercase())
                            && fallback(repository).is_none() =>
                    {
                        format!("{repository} is missing from [repositories]")
                    }
                    Outcome::NoQueue { reason }
                        if matches!(self.starts.get(launch)?.source, Source::Confirmed { .. }) =>
                    {
                        reason.clone()
                    }
                    _ => return None,
                };
                let card = ship_card(claims, &self.starts, launch)?;
                Some((card.to_ascii_lowercase(), reason))
            })
            .collect()
    }

    pub(super) fn pending(&self, lane: &str) -> &[PathBuf] {
        self.pending
            .get(&lane.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }

    /// A setup release can be the first time we learn a card's repository.
    /// Use the newest mapping across starts, even if the next start is elsewhere.
    pub(super) fn base_repository(&self, card: &str) -> Option<&str> {
        self.outcomes
            .values()
            .filter_map(|(at, outcome)| match outcome {
                Outcome::RetryBase {
                    card: claimed,
                    repository,
                } if same(card, claimed) => Some((at, repository.as_str())),
                _ => None,
            })
            .max_by_key(|(at, _)| *at)
            .map(|(_, repository)| repository)
    }

    /// A mismatch is published before release. Only a later demand that offers
    /// that gate again can spend its skip. Keep this per launch: another ship
    /// can clear the failure streak before either outcome is observed.
    pub(super) fn skip_ships(
        &mut self,
        claims: &super::history::History,
        cards: &[String],
        began: SystemTime,
    ) -> bool {
        let mut skip = false;
        self.ship_holds.retain(|launch, hold| {
            if hold.at >= began || worker_running(&hold.log, super::SHIP, launch) {
                skip = true;
                return true;
            }
            let card = ship_card(claims, &self.starts, launch);
            if card.is_some_and(|card| !cards.iter().any(|c| same(c, card))) {
                return true;
            }
            skip = true;
            hold.skipped();
            false
        });
        skip
    }

    pub(super) fn record(&mut self, launch: &Id, at: SystemTime, outcome: Outcome) {
        self.outcomes
            .insert(launch.as_str().to_ascii_lowercase(), (at, outcome));
    }

    pub(super) fn completed(&self, launch: &str) -> bool {
        self.outcomes.contains_key(&launch.to_ascii_lowercase())
    }

    pub(super) fn failed(&self, launch: &str) -> bool {
        matches!(
            self.outcomes.get(&launch.to_ascii_lowercase()),
            Some((_, Outcome::Failed { .. }))
        )
    }

    /// The commit a launch's claim could not fetch, and the origin that lacks it.
    pub(super) fn not_in_origin(&self, launch: &str) -> Option<(&str, &str)> {
        match self.outcomes.get(&launch.to_ascii_lowercase())? {
            (_, Outcome::NotInOrigin { commit, origin }) => Some((commit, origin)),
            _ => None,
        }
    }

    pub(super) fn stopped(&self, launch: &str) -> Option<(SystemTime, Stage)> {
        match self.outcomes.get(&launch.to_ascii_lowercase())? {
            (at, Outcome::Failed { stage, .. }) => Some((*at, *stage)),
            (
                at,
                Outcome::Unlisted { .. } | Outcome::RetryBase { .. } | Outcome::NotInOrigin { .. },
            ) => Some((*at, Stage::AfterClaim)),
            (at, Outcome::Unclaimed) => Some((*at, Stage::BeforeClaim)),
            (
                _,
                Outcome::Reading
                | Outcome::Ready
                | Outcome::NoQueue { .. }
                | Outcome::Blocked { .. },
            ) => None,
        }
    }

    fn streaks(&self) -> Streaks<'_> {
        let mut observed: Vec<_> = self
            .starts
            .iter()
            .filter_map(|(key, start)| {
                let (at, outcome) = self.outcomes.get(key)?;
                Some((*at, start, outcome))
            })
            .collect();
        // Use completion order. For equal timestamps, break ties by start
        // order and keep that order when API history catches up.
        observed.sort_unstable_by_key(|(at, start, _)| (*at, &start.source));
        let mut streaks = Streaks::default();
        for (at, Start { lane, launch, .. }, outcome) in observed {
            let key = lane.to_ascii_lowercase();
            match outcome {
                // Learning a repository is an expected retry and leaves backoff alone. A
                // commit origin lacks pauses the lane with a fault instead.
                Outcome::Unclaimed
                | Outcome::Reading
                | Outcome::Unlisted { .. }
                | Outcome::RetryBase { .. }
                | Outcome::NotInOrigin { .. } => {
                    continue;
                }
                Outcome::Ready | Outcome::NoQueue { .. } => {
                    streaks.failing.remove(&key);
                }
                Outcome::Failed { reason, .. } | Outcome::Blocked { reason } => {
                    let count = streaks
                        .failing
                        .get(&key)
                        .map_or(1, |last| last.count.saturating_add(1));
                    let failure = Failure {
                        lane,
                        launch: launch.as_str(),
                        count,
                        reason,
                        at,
                    };
                    if count == ALERT {
                        streaks.alerts.insert(key.clone(), failure);
                    }
                    streaks.failing.insert(key, failure);
                }
            }
        }
        streaks
    }

    fn retry_at(&self, failure: &Failure<'_>, every: Duration) -> SystemTime {
        // A slow pass can start well before setup fails, and replay can see it much later.
        let deadline = failure.at + failure.wait(every);
        let persist = || -> Result<SystemTime, Error> {
            let launch: Id = failure
                .launch
                .to_ascii_lowercase()
                .parse()
                .map_err(Error::Input)?;
            let dir = self.root.join("setup-retries");
            let path = dir.join(format!("{launch}.json"));
            if let Some((_, Retry { count, at })) = setup::read(&path)?
                && count == failure.count
            {
                return Ok(at);
            }
            fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
            setup::write(
                &path,
                &Retry {
                    count: failure.count,
                    at: deadline,
                },
            )?;
            Ok(deadline)
        };
        persist().unwrap_or_else(|error| {
            tracing::info!(
                lane = failure.lane,
                launch = failure.launch,
                "cm run: cannot save setup retry on {}: {error}",
                failure.lane
            );
            deadline
        })
    }
}

pub(super) fn log_path(logs: &Path, launch: &Id) -> PathBuf {
    logs.join(format!("{launch}.log"))
}

pub(super) fn lock_log(log: &Path) -> Result<Option<fs::File>, Error> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(log)
        .map_err(|error| Error::io(log, error))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(Error::io(log, error)),
    }
}

/// An earlier worker either publishes its claim or setup failure,
/// or drops its log lock on exit. Neither requires the loop to stay alive.
pub(crate) async fn wait_for_claims(logs: &[PathBuf]) -> Result<(), Error> {
    for log in logs {
        let status = log.with_extension("setup.json");
        let marker = setup::claimed(&status);
        // The terminal record replaces the marker. Check in publication order.
        while !marker.try_exists().map_err(|e| Error::io(&marker, e))?
            && !status.try_exists().map_err(|e| Error::io(&status, e))?
            && lock_log(log)?.is_none()
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    Ok(())
}

fn worker_running(log: &Path, lane: &str, launch: &str) -> bool {
    matches!(worker_state(log, lane, launch), Worker::Running)
}

enum Worker {
    Running,
    Exited(SystemTime),
    Unknown,
}

fn worker_state(log: &Path, lane: &str, launch: &str) -> Worker {
    let state = lock_log(log).and_then(|lock| match lock {
        None => Ok(Worker::Running),
        Some(file) => file
            .metadata()
            .and_then(|meta| meta.modified())
            .map(Worker::Exited)
            .map_err(|error| Error::io(log, error)),
    });
    match state {
        Ok(state) => state,
        Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => Worker::Unknown,
        Err(error) => {
            super::logging::diagnostic!(
                lane = lane,
                launch = launch,
                "cm run: cannot check setup worker: {error}"
            );
            Worker::Unknown
        }
    }
}

fn read_outcome(path: &Path, lane: &str, launch: &Id) -> Option<(SystemTime, Outcome)> {
    setup::read(path).unwrap_or_else(|error| {
        super::logging::diagnostic!(
            lane = lane,
            launch = launch.as_str(),
            "cm run: cannot read worktree setup: {error}"
        );
        None
    })
}

#[derive(Default)]
struct Streaks<'a> {
    failing: BTreeMap<String, Failure<'a>>,
    alerts: BTreeMap<String, Failure<'a>>,
}

#[derive(Clone, Copy)]
struct Failure<'a> {
    lane: &'a str,
    launch: &'a str,
    count: u32,
    reason: &'a str,
    at: SystemTime,
}

#[derive(Deserialize, Serialize)]
struct Retry {
    count: u32,
    at: SystemTime,
}

struct Hold {
    lane: String,
    launch: String,
    count: u32,
    reason: String,
    retry_at: SystemTime,
}

impl Failure<'_> {
    fn threshold(&self) -> u32 {
        // Back off immediately on checkout failures. Unlisted gates are handled separately.
        if same(self.lane, super::SHIP) {
            1
        } else {
            HOLD
        }
    }

    fn wait(&self, every: Duration) -> Duration {
        let passes = 1 << (self.count - self.threshold()).min(10);
        every.saturating_mul(passes).min(MAX_WAIT)
    }
}

pub(super) enum Starts {
    Open,
    Hold,
    Retry,
}

#[derive(Default)]
pub(super) struct Lanes {
    held: BTreeMap<String, Hold>,
    alerted: BTreeMap<String, String>,
}

impl Lanes {
    pub(super) fn refresh(&mut self, history: &History, every: Duration) {
        let mut old = std::mem::take(&mut self.held);
        let streaks = history.streaks();
        for (key, failure) in streaks.alerts {
            if self
                .alerted
                .get(&key)
                .is_some_and(|launch| launch == failure.launch)
            {
                continue;
            }
            match Alert::record(
                &history.alerts,
                failure.launch,
                failure.lane,
                failure.count,
                failure.reason,
                failure.at,
            ) {
                Ok(alert) => {
                    self.alerted.insert(key, failure.launch.to_owned());
                    if let Some(alert) = alert {
                        tracing::info!(
                            lane = failure.lane,
                            launch = failure.launch,
                            "cm run: {alert}"
                        );
                    }
                }
                Err(error) => tracing::info!(
                    lane = failure.lane,
                    launch = failure.launch,
                    "cm run: cannot save setup alert on {}: {error}",
                    failure.lane
                ),
            }
        }
        for (key, failure) in streaks.failing {
            if failure.count < failure.threshold() {
                continue;
            }
            let hold = old
                .remove(&key)
                .filter(|hold| hold.launch == failure.launch && hold.count == failure.count)
                .unwrap_or_else(|| Hold {
                    lane: failure.lane.to_owned(),
                    launch: failure.launch.to_owned(),
                    count: failure.count,
                    reason: failure.reason.to_owned(),
                    retry_at: history.retry_at(&failure, every),
                });
            self.held.insert(key, hold);
        }
    }

    pub(super) fn print_holds(&self, printed: &mut BTreeSet<String>) {
        for (key, hold) in &self.held {
            // Ship failures are reported per launch when the outcome arrives.
            if key != super::SHIP && printed.insert(key.clone()) {
                tracing::info!(
                    lane = hold.lane,
                    launch = hold.launch,
                    "cm run: hold: {}: setup failing ({} in a row): {}",
                    hold.lane,
                    hold.count,
                    hold.reason
                );
            }
        }
    }

    pub(super) fn starts(&self, history: &History, lane: &str, began: SystemTime) -> Starts {
        let lane = lane.to_ascii_lowercase();
        if lane == super::SHIP && history.ship_holds.values().any(|hold| hold.at >= began) {
            return Starts::Hold;
        }
        match self.held.get(&lane) {
            Some(hold) if began < hold.retry_at || history.pending.contains_key(&lane) => {
                Starts::Hold
            }
            Some(_) => Starts::Retry,
            None => Starts::Open,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant, UNIX_EPOCH};

    fn history(root: &Path) -> History {
        History {
            root: root.to_owned(),
            alerts: root.join("alerts"),
            starts: BTreeMap::new(),
            outcomes: BTreeMap::new(),
            pending: BTreeMap::new(),
            ship_holds: BTreeMap::new(),
            running_ships: BTreeMap::new(),
        }
    }

    fn event(seq: u64) -> Logged {
        serde_json::from_value(serde_json::json!({
            "seq": seq, "at": seq, "actor": "run", "verb": "start",
            "lane": "Build", "launch": format!("launch-{seq}"),
        }))
        .unwrap()
    }

    #[test]
    fn retry_deadlines_double_to_ten_minutes_and_survive_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history(dir.path());
        let mut lanes = Lanes::default();
        let every = Duration::from_secs(60);
        let mut began = UNIX_EPOCH + Duration::from_secs(1000);
        for (index, seconds) in [0, 0, 60, 120, 240, 480, 600, 600, 600, 600]
            .into_iter()
            .enumerate()
        {
            let event = event(index as u64 + 1);
            let launch = event.launch.as_ref().unwrap().parse().unwrap();
            history.recover(&[event]);
            // A slow pass can take longer than the entire retry delay before setup fails.
            let failed_at = began + every * 3;
            history.record(
                &launch,
                failed_at,
                Outcome::Failed {
                    stage: Stage::BeforeClaim,
                    reason: "clone failed".into(),
                },
            );
            lanes.refresh(&history, every);
            assert!(matches!(
                lanes.starts(&history, "review", began),
                Starts::Open
            ));
            if seconds == 0 {
                assert!(matches!(
                    lanes.starts(&history, "build", began),
                    Starts::Open
                ));
                began = failed_at + every;
                continue;
            }
            let retry = failed_at + Duration::from_secs(seconds);
            assert!(matches!(
                lanes.starts(&history, "build", failed_at),
                Starts::Hold
            ));
            // A new runner checks at a different cadence and still keeps the original deadline.
            lanes = Lanes::default();
            lanes.refresh(&history, every * 2);
            assert!(matches!(
                lanes.starts(&history, "build", retry - Duration::from_secs(1)),
                Starts::Hold
            ));
            assert!(matches!(
                lanes.starts(&history, "build", retry),
                Starts::Retry
            ));
            began = retry;
        }
        let success = event(11);
        let launch = success.launch.as_ref().unwrap().parse().unwrap();
        history.recover(&[success]);
        history.record(&launch, began, Outcome::Ready);
        lanes.refresh(&history, every);
        assert!(matches!(
            lanes.starts(&history, "build", began),
            Starts::Open
        ));
    }

    #[test]
    fn a_live_reader_preserves_the_streak_until_it_reports() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history(dir.path());
        let logs = dir.path();
        let mut lanes = Lanes::default();
        let every = Duration::from_secs(10);
        for (index, outcome) in [
            Outcome::Failed {
                stage: Stage::BeforeClaim,
                reason: "checkout".into(),
            },
            Outcome::Blocked {
                reason: "no subject".into(),
            },
            Outcome::Reading,
        ]
        .iter()
        .enumerate()
        {
            let launch = format!("read-{index}").parse().unwrap();
            history.confirm("review", &launch, logs, "gate");
            setup::write(&setup::path(logs, &launch), outcome).unwrap();
        }
        let launch = "read-2".parse().unwrap();
        let log = fs::File::create(log_path(logs, &launch)).unwrap();
        log.try_lock().unwrap();
        history.refresh();
        assert_eq!(history.streaks().failing["review"].count, 2);
        setup::write(
            &setup::path(logs, &launch),
            &Outcome::Blocked {
                reason: "offline".into(),
            },
        )
        .unwrap();
        history.refresh();
        lanes.refresh(&history, every);
        assert!(matches!(
            lanes.starts(&history, "review", SystemTime::now()),
            Starts::Hold
        ));
        let retry = "read-3".parse().unwrap();
        history.confirm("review", &retry, logs, "gate");
        let log = fs::File::create(log_path(logs, &retry)).unwrap();
        log.try_lock().unwrap();
        let path = setup::path(logs, &retry);
        setup::write(&path, &Outcome::Reading).unwrap();
        history.refresh();
        lanes.refresh(&history, every);
        assert!(matches!(
            lanes.starts(&history, "review", SystemTime::now() + every * 2),
            Starts::Hold
        ));
        setup::write(&path, &Outcome::Ready).unwrap();
        history.refresh();
        lanes.refresh(&history, every);
        assert!(matches!(
            lanes.starts(&history, "review", SystemTime::now()),
            Starts::Open
        ));
    }

    #[test]
    fn first_ship_failure_skips_the_next_pass_even_after_a_slow_pass() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history(dir.path());
        let mut lanes = Lanes::default();
        let every = Duration::from_secs(60);
        let failed = UNIX_EPOCH + every;
        let launch = "ship-start".parse().unwrap();
        history.confirm("Ship", &launch, dir.path(), "gate");
        let path = setup::path(dir.path(), &launch);
        setup::write(
            &path,
            &Outcome::Failed {
                stage: Stage::AfterClaim,
                reason: "wrong repository".into(),
            },
        )
        .unwrap();
        fs::File::open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(failed))
            .unwrap();
        history.refresh();
        lanes.refresh(&history, every);
        let next = failed + every * 2;
        let claims = super::super::history::History::default();
        assert!(matches!(
            lanes.starts(&history, "ship", UNIX_EPOCH),
            Starts::Hold
        ));
        let log = fs::File::create(log_path(dir.path(), &launch)).unwrap();
        log.try_lock().unwrap();
        assert!(history.skip_ships(&claims, &["gate".into()], next));
        log.unlock().unwrap();
        // The worker may have exited before release was confirmed. An unrelated
        // gate alone cannot spend the skip, even if the retry deadline passed.
        assert!(!history.skip_ships(&claims, &["other".into()], next));
        assert!(history.skip_ships(&claims, &["GATE".into()], next));
        assert!(!history.skip_ships(&claims, &["gate".into()], next + every));
        assert!(matches!(
            lanes.starts(&history, "ship", next + every),
            Starts::Retry
        ));
    }

    #[test]
    fn running_ship_blocks_a_gate_as_soon_as_it_reports_no_queue() {
        let dir = tempfile::tempdir().unwrap();
        let mut history = history(dir.path());
        let launch = "ship-start".parse().unwrap();
        history.confirm("ship", &launch, dir.path(), "gate");
        let log = fs::File::create(log_path(dir.path(), &launch)).unwrap();
        log.try_lock().unwrap();
        let path = setup::path(dir.path(), &launch);
        setup::write(&path, &Outcome::Ready).unwrap();
        history.refresh();
        assert_eq!(history.running_ships(), 1);
        setup::write(
            &path,
            &Outcome::NoQueue {
                reason: "no queue".into(),
            },
        )
        .unwrap();
        history.refresh();
        assert_eq!(history.running_ships(), 1);
        let claims = super::super::history::History::default();
        let source = super::super::ship::Source::Checkout(dir.path());
        assert!(history.blocked_ships(&claims, source).contains_key("gate"));
    }

    #[test]
    fn a_worker_crash_releases_its_log_lock_without_recording_a_setup() {
        let dir = tempfile::tempdir().unwrap();
        let launch = "launch-1".parse().unwrap();
        let log = log_path(dir.path(), &launch);
        let mut history = history(dir.path());
        history.confirm("build", &launch, dir.path(), "first");
        history.refresh();
        assert!(!history.completed(launch.as_str()), "no log is not an exit");
        let file = fs::File::create(&log).unwrap();
        file.try_lock().unwrap();
        let mut command = std::process::Command::new("sleep");
        command.arg("30").stdout(file);
        let mut worker = command.spawn().unwrap();
        drop(command);
        history.refresh();
        assert_eq!(history.pending("BUILD"), std::slice::from_ref(&log));
        assert!(!history.completed(launch.as_str()));
        worker.kill().unwrap();
        worker.wait().unwrap();
        // Another test's process can briefly inherit the descriptor between
        // fork and exec. Wait for that copy to close as well.
        let deadline = Instant::now() + Duration::from_secs(3);
        while worker_running(&log, "build", launch.as_str()) {
            assert!(
                Instant::now() < deadline,
                "crashed worker's log stayed locked"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(read_outcome(&setup::path(dir.path(), &launch), "build", &launch).is_none());
        history.refresh();
        assert!(history.pending("build").is_empty());
        assert!(matches!(
            history.stopped(launch.as_str()),
            Some((_, Stage::BeforeClaim))
        ));
        assert!(!history.failed(launch.as_str()));
    }
}
