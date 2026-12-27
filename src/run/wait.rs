//! Remember lane holds and read failures independently across loop passes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::fs::File;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::gauge::{Account, Override, Reserve, Standing, Why, Window};
use super::repeat::lock_file;
use super::stamp;
use super::stuck::Releases;
use crate::api::types;
use crate::error::Error;
use crate::id::{Id, same};
use crate::{setup, tokens};

#[derive(PartialEq, Eq)]
enum Reason {
    Ceiling(NonZeroUsize, u64),
    /// Every account the lane lists, and what holds each.
    Accounts(Vec<(String, Cause)>),
    Fault,
    /// By the settings, not for anything wrong.
    Paused,
}

#[derive(PartialEq, Eq)]
enum Cause {
    SignedOut,
    Refused,
    /// The only account's, read or not: its own notes say which.
    Gauge(Window),
    Ceiling(Window),
    Unread(Window),
}

/// One held line for every account, and its reason without the readings, which change.
fn accounts_held(held: &[(Account<'_>, Why<'_>)]) -> (Vec<(String, Cause)>, String) {
    let reason = held.iter().map(|(account, why)| {
        let cause = match why {
            Why::SignedOut => Cause::SignedOut,
            Why::Refused => Cause::Refused,
            Why::Gauge(only) if held.len() == 1 => Cause::Gauge(only.window),
            Why::Gauge(held) if held.read => Cause::Ceiling(held.window),
            Why::Gauge(held) => Cause::Unread(held.window),
        };
        (account.to_string(), cause)
    });
    let detail: Vec<_> = held
        .iter()
        .map(|(account, why)| format!("{account} {why}"))
        .collect();
    (reason.collect(), detail.join("; "))
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Read {
    Demand,
    Events,
    Board,
    Ancestry,
    Configuration,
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
    pub running: Vec<Running>,
    pub held_since_reset: Option<u64>,
    pub unread: BTreeSet<String>,
    #[serde(default)]
    pub signed_out: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub setup_holds: BTreeMap<String, String>,
    #[serde(flatten)]
    pub releases: Releases,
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

#[derive(PartialEq, Eq)]
enum DutyHold {
    Other(String),
    Accounts(Vec<(String, Cause)>),
}

pub(super) struct Notices {
    pub status: Status,
    /// The epoch's state directory, for the lock on the status file.
    dir: PathBuf,
    lanes: BTreeMap<String, Reason>,
    failed: BTreeSet<Read>,
    // What we last announced about the gauge_override of each account with an unread gauge.
    unread: BTreeMap<String, (Window, String)>,
    // Only a successful read at or above the limit can end a named run.
    pub(super) spend_limit: Option<(f64, f64)>,
    // What last held the adjudication duty, as said.
    adjudication: Option<DutyHold>,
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
        let (since, demand_at, releases) = match previous {
            Some((_, s)) => (s.since, s.demand_at, s.releases),
            None => (tokens::now(), None, Releases::default()),
        };
        Ok(Self {
            dir: dir.to_owned(),
            status: Status {
                epoch: epoch.clone(),
                since,
                demand_at,
                waiting_at: None,
                running: Vec::new(),
                held_since_reset: None,
                unread: BTreeSet::new(),
                signed_out: Vec::new(),
                setup_holds: BTreeMap::new(),
                releases,
            },
            unread: BTreeMap::new(),
            spend_limit: None,
            lanes: BTreeMap::new(),
            failed: BTreeSet::new(),
            adjudication: None,
        })
    }

    /// An override can expire during a pass, even between a gauge read and
    /// the start it was to allow. Use the same standing as the start check.
    pub(super) fn publish<'a>(
        &mut self,
        path: &Path,
        lookup: impl Fn(&str) -> Option<(&'a Override, Reserve)>,
    ) -> Result<(), Error> {
        let now = time::OffsetDateTime::now_utc();
        self.status.unread.clear();
        for name in self.unread.keys() {
            if let Some((owner, reserve)) = lookup(name) {
                let account = Account::parse(name).map_err(|e| Error::Input(e.to_string()))?;
                let ceiling = reserve.weekly_ceiling(account);
                if matches!(owner.standing(&ceiling, now), Standing::BelowCeiling(_)) {
                    continue;
                }
            }
            self.status.unread.insert(name.clone());
        }
        // A loop that waits for this one can write the same file, and only it sets the time.
        let _alone = self.alone()?;
        match self.written(path) {
            Ok(written) => self.status.waiting_at = written.and_then(|s| s.waiting_at),
            Err(error) => tracing::info!("cm run: replacing the status file: {error}"),
        }
        setup::write(path, &self.status)
    }

    /// Says that this loop waits for a motorcade. One started with the same settings writes the
    /// same file, so everything else in it stays.
    pub(super) fn waiting(&mut self, path: &Path) -> Result<(), Error> {
        let now = Some(tokens::now());
        let _alone = self.alone()?;
        if let Some(mut written) = self.written(path)? {
            written.waiting_at = now;
            return setup::write(path, &written);
        }
        self.status.waiting_at = now;
        setup::write(path, &self.status)
    }

    /// Held from reading the status file to writing it, so neither loop drops what the other
    /// wrote between.
    fn alone(&self) -> Result<File, Error> {
        const LOCK: &str = "status.lock";
        let file = lock_file(&self.dir, LOCK)?;
        file.lock()
            .map_err(|e| Error::io(&self.dir.join(LOCK), e))?;
        Ok(file)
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
            Err(error) if self.failed.insert(read) => {
                let name = match read {
                    Read::Demand => "demand",
                    Read::Events => "events",
                    Read::Board => "board",
                    Read::Ancestry => "card ancestry",
                    Read::Configuration => "configuration",
                    Read::Spend => "spend",
                };
                tracing::info!("cm run: {name}: {}. Skipping starts", one_line(error));
            }
            Err(_) => {}
        }
    }

    pub(super) async fn refresh_spend(&mut self, limit: Option<f64>) {
        self.spend_limit = None;
        let Some(limit) = limit else {
            self.status.held_since_reset = None;
            self.failed.remove(&Read::Spend);
            return;
        };
        let reading = crate::spend::current(&self.status.epoch).await;
        self.read(Read::Spend, &reading);
        let Ok((reset, amount, sources)) = reading else {
            return;
        };
        tracing::debug!("cm run: spent ${amount:.2} ({sources})");
        if limit - amount > ROUNDING {
            self.status.held_since_reset = None;
            return;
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
    }

    pub(super) fn spend_held(&self) -> bool {
        self.status.held_since_reset.is_some() || self.failed.contains(&Read::Spend)
    }

    pub(super) fn sign_outs(&mut self, accounts: Vec<String>) {
        for account in &accounts {
            self.unread.remove(account);
        }
        self.status.signed_out = accounts;
    }

    /// An unread gauge, with the error and the account's override, is said once until the
    /// override's standing changes or the gauge reads again.
    pub(super) fn gauge(
        &mut self,
        account: Account<'_>,
        unread: Option<(Window, impl Display, Standing<'_>)>,
    ) {
        let account = account.to_string();
        let Some((window, error, standing)) = unread else {
            if let Some((window, _)) = self.unread.remove(&account) {
                tracing::info!(account, "cm run: {account} {window} gauge reads again");
            }
            return;
        };
        let owner = match standing {
            Standing::Absent => String::new(),
            Standing::BelowCeiling(owner) => format!(
                " gauge_override stands in: {account} starts as if at {owner}, or until the gauge reads again."
            ),
            Standing::AtCeiling(owner) => {
                format!(" gauge_override {owner} is not below the ceiling.")
            }
            Standing::Ended(owner) => format!(" gauge_override ended at {}.", owner.until),
        };
        if self
            .unread
            .get(&account)
            .is_some_and(|(_, last)| last == &owner)
        {
            return;
        }
        let held = match standing {
            Standing::BelowCeiling(_) => String::new(),
            Standing::Absent | Standing::AtCeiling(_) | Standing::Ended(_) => format!(
                " No new starts on {account} until the gauge reads again, even with push_through."
            ),
        };
        tracing::info!(
            account,
            "cm run: owner note: codexbar failed to read the {account} {window} gauge twice ({}).{owner}{held}",
            one_line(error)
        );
        self.unread.insert(account, (window, owner));
    }

    pub(super) fn demand(&mut self, rows: &[types::LaneDemand]) {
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
            let account = match &reason {
                Reason::Accounts(held) => Some(
                    held.iter()
                        .map(|(account, _)| account.as_str())
                        .collect::<Vec<_>>()
                        .join(", "),
                ),
                _ => None,
            };
            tracing::info!(lane, account, "cm run: {lane} held ({})", one_line(detail));
            self.lanes.insert(key, reason);
        }
    }

    /// What holds the adjudication duty this pass, said once until it changes; none clears it.
    pub(super) fn adjudication(&mut self, hold: Option<String>) {
        match hold {
            None => self.adjudication = None,
            Some(detail) => self.say_adjudication(DutyHold::Other(detail.clone()), detail),
        }
    }

    pub(super) fn adjudication_accounts(&mut self, held: &[(Account<'_>, Why<'_>)]) {
        // The refusal's own line already says it for a list of one.
        if let [(_, Why::Refused | Why::SignedOut)] = held {
            self.adjudication = None;
            return;
        }
        let (reason, detail) = accounts_held(held);
        self.say_adjudication(DutyHold::Accounts(reason), detail);
    }

    fn say_adjudication(&mut self, reason: DutyHold, detail: String) {
        if self.adjudication.as_ref() != Some(&reason) {
            tracing::info!("cm run: adjudicate held ({})", one_line(detail));
            self.adjudication = Some(reason);
        }
    }

    pub(super) fn paused(&mut self, lane: &str, why: impl Display) {
        self.say(lane, Reason::Paused, why);
    }

    pub(super) fn fault(&mut self, lane: &str, error: impl Display) {
        self.say(lane, Reason::Fault, format_args!("fault: {error}"));
    }

    pub(super) fn accounts_hold(&mut self, lane: &str, held: &[(Account<'_>, Why<'_>)]) {
        // The refusal's own line already says it for a list of one.
        if let [(_, Why::Refused | Why::SignedOut)] = held {
            return;
        }
        let (reason, detail) = accounts_held(held);
        self.say(lane, Reason::Accounts(reason), detail);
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
            passing.publish(&path, |_| None).unwrap();
            passing.status.demand_at = Some(8);
            std::thread::scope(|scope| {
                scope.spawn(|| passing.publish(&path, |_| None).unwrap());
                scope.spawn(|| waiting.waiting(&path).unwrap());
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
