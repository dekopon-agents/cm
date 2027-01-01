//! Remember lane holds and read failures independently across loop passes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::forge::{Failed, Forge, Pull, State};
use super::gauge::{Account, Window};
use super::repeat::lock_file;
use super::stamp;
use super::stuck::Releases;
use crate::api::types;
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::id::{Id, same};
use crate::{setup, spend, tokens};

#[derive(PartialEq, Eq)]
enum Reason {
    Ceiling(NonZeroUsize, u64),
    /// The API’s reasons for holding this provider.
    Accounts(String),
    Fault,
    /// By the settings, not for anything wrong.
    Paused,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Read {
    Demand,
    Events,
    Board,
    Ancestry,
    Configuration,
    Accounts,
    Admit(super::repeat::Provider),
    Spend,
}

/// The API and the outbox add the same costs in another order, so a sum that is the limit can
/// come out just under it. It holds all the same.
const ROUNDING: f64 = 1e-6;

/// One loop serves one epoch. Keep its last successful read across restarts,
/// including the beginning of the wait if it has never reached the API.
#[derive(Serialize, Deserialize)]
pub(crate) struct Status {
    pub epoch: Id,
    pub since: u64,
    pub demand_at: Option<u64>,
    /// When the loop last said that it waits for a motorcade to end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting_at: Option<u64>,
    /// A repository motorcade continues the standing loop's daily sweep.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_archive_try: Option<u64>,
    pub running: Vec<Running>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blocked_starts: Vec<super::blocked::Start>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ship_workers: Vec<super::blocked::Ship>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preceptor: Option<Preceptor>,
    pub held_since_reset: Option<u64>,
    pub unread: BTreeSet<String>,
    #[serde(default)]
    pub signed_out: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub setup_holds: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub remint: BTreeSet<String>,
    #[serde(flatten)]
    pub releases: Releases,
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Preceptor {
    pub active: Option<Reader>,
    pub last_completed: Option<Reader>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Reader {
    pub card: String,
    pub launch: String,
    pub cost_usd: Option<f64>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Running {
    pub card: String,
    pub opened: Option<u64>,
}

impl Status {
    pub fn path(settings: &Path) -> PathBuf {
        settings.with_added_extension("status.json")
    }
}

pub(super) struct Notices {
    pub status: Status,
    /// The epoch's state directory, for the lock on the status file.
    dir: PathBuf,
    lanes: BTreeMap<String, Reason>,
    merges: BTreeMap<String, Result<State, String>>,
    failed: BTreeMap<Read, String>,
    unread: BTreeMap<String, Window>,
    totals: spend::Totals,
    // Only a successful read at or above the limit can end a named run.
    pub(super) spend_limit: Option<(f64, f64)>,
    // What last held the adjudication duty, as said.
    adjudication: Option<String>,
}

pub(super) fn one_line(detail: impl Display) -> String {
    detail
        .to_string()
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
}

impl Notices {
    pub(super) fn new(epoch: &Id, dir: &Path, path: &Path) -> Result<Self, Error> {
        let previous = setup::read::<Status>(path)?.filter(|(_, s)| s.epoch == *epoch);
        let last_archive_try = previous.as_ref().and_then(|(_, s)| s.last_archive_try);
        let (since, demand_at, releases, ship_workers, blocked_starts) = match previous {
            Some((_, s)) => (
                s.since,
                s.demand_at,
                s.releases,
                s.ship_workers,
                s.blocked_starts,
            ),
            None => (
                tokens::now(),
                None,
                Releases::default(),
                Vec::new(),
                Vec::new(),
            ),
        };
        Ok(Self {
            dir: dir.to_owned(),
            status: Status {
                epoch: epoch.clone(),
                since,
                demand_at,
                waiting_at: None,
                last_archive_try,
                running: Vec::new(),
                blocked_starts,
                ship_workers,
                preceptor: None,
                held_since_reset: None,
                unread: BTreeSet::new(),
                signed_out: Vec::new(),
                setup_holds: BTreeMap::new(),
                remint: BTreeSet::new(),
                releases,
            },
            unread: BTreeMap::new(),
            totals: spend::Totals::default(),
            spend_limit: None,
            lanes: BTreeMap::new(),
            merges: BTreeMap::new(),
            failed: BTreeMap::new(),
            adjudication: None,
        })
    }

    pub(super) fn resume_archive(&mut self, path: &Path) -> Result<(), Error> {
        if let Some(written) = self.written(path)? {
            self.status.last_archive_try = written.last_archive_try;
        }
        Ok(())
    }

    pub(super) fn publish(&mut self, path: &Path) -> Result<(), Error> {
        self.status.unread = self.unread.keys().cloned().collect();
        // A loop that waits for this one can write the same file, and only it sets the time.
        let _alone = self.alone()?;
        match self.written(path) {
            Ok(Some(written)) => {
                self.status.waiting_at = written.waiting_at;
                for start in &mut self.status.blocked_starts {
                    start.resume(&written.blocked_starts);
                }
            }
            Ok(None) => self.status.waiting_at = None,
            Err(error) => tracing::info!("cm run: replacing the status file: {error}"),
        }
        setup::write(path, &self.status)
    }

    /// Says that this loop waits for a motorcade. One started with the same settings writes the
    /// same file. A repository motorcade still observes failed starts.
    pub(super) fn waiting(&mut self, path: &Path, scoped: bool) -> Result<(), Error> {
        self.status.blocked_starts.clear();
        let now = Some(tokens::now());
        let _alone = self.alone()?;
        if let Some(mut written) = self.written(path)? {
            if !scoped {
                written.blocked_starts.clear();
            }
            written.waiting_at = now;
            return setup::write(path, &written);
        }
        self.status.waiting_at = now;
        setup::write(path, &self.status)
    }

    /// Held from reading the status file to writing it, so neither loop drops what the other
    /// wrote between.
    fn alone(&self) -> Result<FileLock, Error> {
        const LOCK: &str = "status.lock";
        let file = lock_file(&self.dir, LOCK)?;
        FileLock::lock(file).map_err(|e| Error::io(&self.dir.join(LOCK), e))
    }

    /// The file as it stands, if it is this epoch's.
    fn written(&self, path: &Path) -> Result<Option<Status>, Error> {
        let written = setup::read::<Status>(path)?.map(|(_, status)| status);
        Ok(written.filter(|status| status.epoch == self.status.epoch))
    }

    pub(super) fn read<T, E: Display>(&mut self, read: Read, result: &Result<T, E>) {
        match result {
            Ok(_) => {
                if read == Read::Demand {
                    self.status.demand_at = Some(tokens::now());
                }
                self.failed.remove(&read);
            }
            Err(error) => {
                let detail = one_line(error);
                // Registration, local folders and the API itself can fail in
                // succession. Each calls for a different remedy.
                if let Some(previous) = self.failed.insert(read, detail.clone())
                    && (!matches!(read, Read::Admit(_)) || previous == detail)
                {
                    return;
                }
                let name = match read {
                    Read::Demand => "demand",
                    Read::Events => "events",
                    Read::Board => "board",
                    Read::Ancestry => "card ancestry",
                    Read::Accounts => "quota accounts",
                    Read::Admit(_) => "quota admit",
                    Read::Configuration => "configuration",
                    Read::Spend => "spend",
                };
                let prefix = match read {
                    Read::Accounts | Read::Admit(_) => "owner note: ",
                    _ => "",
                };
                tracing::info!("cm run: {prefix}{name}: {detail}. Skipping starts");
            }
        }
    }

    pub(super) async fn refresh_spend(
        &mut self,
        limit: Option<f64>,
    ) -> Option<(f64, spend::Counter)> {
        self.spend_limit = None;
        let Some(limit) = limit else {
            self.status.held_since_reset = None;
            self.failed.remove(&Read::Spend);
            return None;
        };
        let reading = self.totals.current(&self.status.epoch).await;
        self.check_spend(limit, reading)
    }

    /// Keep a counter only while the pass may still start work.
    pub(super) fn check_spend(
        &mut self,
        limit: f64,
        reading: Result<spend::Counter, Error>,
    ) -> Option<(f64, spend::Counter)> {
        self.read(Read::Spend, &reading);
        let counter = reading.ok()?;
        let spend::Counter {
            reset,
            amount,
            ref sources,
            ..
        } = counter;
        tracing::debug!("cm run: spent ${amount:.2} ({sources})");
        if limit - amount > ROUNDING {
            self.status.held_since_reset = None;
            return Some((limit, counter));
        }
        self.spend_limit = Some((amount, limit));
        if self.status.held_since_reset != Some(reset) {
            self.status.held_since_reset = Some(reset);
            // Keep the literal prefix while respecting the loop's log filter.
            if tracing::enabled!(tracing::Level::INFO) {
                eprintln!(
                    "cm run: owner note: spent ${amount:.2} (limit ${limit:.2}). No new starts. Run cm spend to inspect and cm spend reset to resume. {sources}."
                );
            }
        }
        None
    }

    pub(super) fn spend_held(&self) -> bool {
        self.status.held_since_reset.is_some() || self.failed.contains_key(&Read::Spend)
    }

    pub(super) fn sign_outs(&mut self, accounts: Vec<String>) {
        for account in &accounts {
            self.unread.remove(account);
        }
        self.status.signed_out = accounts;
    }

    pub(super) fn gauge(&mut self, account: Account<'_>, unread: Option<(Window, impl Display)>) {
        let account = account.to_string();
        match unread {
            Some((window, error)) => {
                if self.unread.insert(account.clone(), window).is_none() {
                    tracing::info!(
                        account,
                        "cm run: owner note: codexbar failed to read the {account} {window} gauge twice ({}). Asking the API without a reading.",
                        one_line(error)
                    );
                }
            }
            None => {
                if let Some(window) = self.unread.remove(&account) {
                    tracing::info!(account, "cm run: {account} {window} gauge reads again");
                }
            }
        }
    }

    pub(super) fn hand_merge(
        &mut self,
        bug: &str,
        forge: &Forge<'_>,
        read: &Result<Pull, Failed>,
        standing: bool,
    ) {
        let state = read.as_ref().map(|pull| pull.state).map_err(one_line);
        let previous = self.merges.insert(bug.to_ascii_lowercase(), state.clone());
        if standing && previous.is_none() {
            tracing::info!(
                card = bug,
                "cm run: checking {}#{} for a merge by the maintainer",
                forge.repo,
                forge.number
            );
        }
        if previous.as_ref() != Some(&state)
            && let Err(error) = state
        {
            tracing::info!(
                card = bug,
                "cm run: cannot check the hand merge, trying again next pass: {error}"
            );
        }
    }

    pub(super) fn closed(&self, bug: &str) -> bool {
        matches!(
            self.merges.get(&bug.to_ascii_lowercase()),
            Some(Ok(State::Closed))
        )
    }

    pub(super) fn demand(&mut self, rows: &[types::LaneDemand]) {
        self.merges.retain(|bug, _| {
            rows.iter()
                .any(|row| row.claimable.iter().any(|card| same(card, bug)))
        });
        self.lanes.retain(|lane, _| {
            rows.iter()
                .any(|row| same(&row.lane, lane) && !row.claimable.is_empty())
        });
    }

    pub(super) fn started(&mut self, lane: &str) {
        self.lanes.remove(&lane.to_ascii_lowercase());
    }

    fn say(&mut self, lane: &str, reason: Reason, detail: impl Display) {
        let key = lane.to_ascii_lowercase();
        if self.lanes.get(&key) != Some(&reason) {
            tracing::info!(lane, "cm run: {lane} held ({})", one_line(detail));
            self.lanes.insert(key, reason);
        }
    }

    /// What holds the adjudication duty this pass, said once until it changes; none clears it.
    pub(super) fn adjudication(&mut self, hold: Option<String>) {
        if self.adjudication != hold {
            if let Some(detail) = &hold {
                tracing::info!("cm run: adjudicate held ({})", one_line(detail));
            }
            self.adjudication = hold;
        }
    }

    pub(super) fn paused(&mut self, lane: &str, why: impl Display) {
        self.say(lane, Reason::Paused, why);
    }

    pub(super) fn fault(&mut self, lane: &str, error: impl Display) {
        self.say(lane, Reason::Fault, format_args!("fault: {error}"));
    }

    pub(super) fn accounts_hold(&mut self, lane: &str, detail: String) {
        self.say(lane, Reason::Accounts(detail.clone()), detail);
    }

    pub(super) fn ceiling(&mut self, lane: &str, limit: NonZeroUsize, until: u64) {
        self.say(
            lane,
            Reason::Ceiling(limit, until),
            format_args!(
                "hourly ceiling {limit} for wasted starts, frees by {}",
                stamp(until)
            ),
        );
    }
}

/// Where a lane stands in a stretch with nothing claimable and nothing working.
#[derive(Debug, PartialEq, Eq)]
enum Stretch {
    /// Idle since this many seconds after 1970, not yet said.
    Since(u64),
    /// Said once; quiet until the lane has work again.
    Said,
}

/// Each lane the loop starts workers for that sat idle at its last pass.
#[derive(Default)]
pub(super) struct Idle {
    lanes: BTreeMap<String, Stretch>,
}

impl Idle {
    /// Reads one pass: each lane the loop starts workers for, and whether it had anything
    /// claimable or working, at `now`. A lane with work, or not read this pass, starts afresh.
    /// Returns each lane that has now been idle for `limit` seconds, with how long, once per
    /// stretch.
    pub(super) fn observe<'a>(
        &mut self,
        lanes: impl IntoIterator<Item = (&'a str, bool)>,
        now: u64,
        limit: u64,
    ) -> Vec<(&'a str, u64)> {
        let mut said = Vec::new();
        let mut idle = BTreeMap::new();
        for (lane, busy) in lanes {
            let key = lane.to_ascii_lowercase();
            if busy {
                continue;
            }
            let stretch = match self.lanes.remove(&key).unwrap_or(Stretch::Since(now)) {
                Stretch::Since(since) if now.saturating_sub(since) >= limit => {
                    said.push((lane, now.saturating_sub(since)));
                    Stretch::Said
                }
                stretch => stretch,
            };
            idle.insert(key, stretch);
        }
        self.lanes = idle;
        said
    }
}

#[cfg(test)]
mod tests {
    use super::{Idle, Notices};
    use crate::setup;

    /// A motorcade's pass and the standing loop that waits for it, writing one file at once.
    #[test]
    fn two_loops_writing_one_status_file_drop_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let epoch = "demo".parse().unwrap();
        for round in 0..100 {
            let path = dir.path().join(format!("{round}.json"));
            let loops = || Notices::new(&epoch, dir.path(), &path).unwrap();
            let (mut passing, mut waiting) = (loops(), loops());
            passing.status.demand_at = Some(7);
            passing.publish(&path).unwrap();
            passing.status.demand_at = Some(8);
            std::thread::scope(|scope| {
                scope.spawn(|| passing.publish(&path).unwrap());
                scope.spawn(|| waiting.waiting(&path, round % 2 == 0).unwrap());
            });
            let (_, written) = setup::read::<super::Status>(&path).unwrap().unwrap();
            assert!(written.waiting_at.is_some(), "round {round}");
            assert_eq!(written.demand_at, Some(8), "round {round}");
        }
    }

    #[test]
    fn an_idle_lane_is_said_once_at_the_limit_and_again_only_after_work() {
        let mut idle = Idle::default();
        let hour = 3600;
        assert!(idle.observe([("build", false)], 0, hour).is_empty());
        assert!(idle.observe([("build", false)], hour - 1, hour).is_empty());
        assert_eq!(
            idle.observe([("Build", false), ("review", false)], hour, hour),
            [("Build", hour)]
        );
        assert!(idle.observe([("build", false)], 5 * hour, hour).is_empty());
        assert!(idle.observe([("build", true)], 6 * hour, hour).is_empty());
        assert!(
            idle.observe([("build", false)], 7 * hour - 1, hour)
                .is_empty()
        );
        assert_eq!(
            idle.observe([("build", false)], 8 * hour - 1, hour),
            [("build", hour)]
        );
        // A lane the pass did not read starts afresh when it is read again.
        assert!(idle.observe([], 9 * hour, hour).is_empty());
        assert!(idle.observe([("build", false)], 10 * hour, hour).is_empty());
    }
}
