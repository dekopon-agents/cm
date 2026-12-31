//! What only this loop knows, told to the API for the owner's page: where each release stands,
//! and which ship gates wait for a machine. The API keeps the last word on an epoch in memory,
//! so the loop says it again when it changes, and every [`AGAIN`] seconds, which tells a quiet
//! loop from a dead one. Nothing here is read back.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use tokio::time::timeout;

use super::Interrupt;
use crate::api::{
    self,
    types::{CardLine, LoopBody, LoopRelease, MachineWait, StateWord},
};
use crate::error::Error;
use crate::git::unsigned;
use crate::id::{Id, same};
use crate::plan::call;
use crate::run::release::{self, Release, Version};
use crate::run::stuck::{Stands, UNKNOWN};
use crate::run::{SHIP, machine_wait, wait::one_line};
use crate::tokens::{self, Token};

/// The word is said again after this many seconds, changed or not.
const AGAIN: u64 = 10 * 60;
/// How long the reads of the ship gates, and then the send, may each take.
const LIMIT: Duration = Duration::from_secs(10);

/// [`AGAIN`]. Only a debug build, which the tests run, reads `CM_TEST_AGAIN_SECONDS`.
fn again() -> u64 {
    #[cfg(debug_assertions)]
    if let Some(seconds) = std::env::var("CM_TEST_AGAIN_SECONDS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return seconds;
    }
    AGAIN
}

/// The ship gates on the board that could wait for a machine.
pub(super) fn ship_gates(cards: &[CardLine]) -> Vec<String> {
    cards
        .iter()
        .filter(|card| {
            same(&card.lane, SHIP) && matches!(card.state, StateWord::Planned | StateWord::Working)
        })
        .map(|card| card.card.clone())
        .collect()
}

pub(super) type Report = Result<(SystemTime, api::types::Demand), Error>;

/// The word as the last pass left it. A pass that could not read a part leaves that part.
#[derive(Default)]
pub(super) struct Word {
    /// The rows of the settings; none before a pass that read them.
    rows: Option<Vec<String>>,
    releases: BTreeMap<String, LoopRelease>,
    /// Since when a row was seen to stand where nothing kept says since when.
    seen: BTreeMap<String, u64>,
    waits: Vec<MachineWait>,
    /// The word the API last took, and when. None once a send began that it did not answer:
    /// it may hold that word instead.
    sent: Option<(LoopBody, u64)>,
    missing_facts_logged: bool,
}

impl Word {
    /// The settings have these rows, and no others.
    pub(super) fn keep(&mut self, rows: &[&str]) {
        self.releases.retain(|name, _| rows.contains(&&**name));
        self.seen.retain(|name, _| rows.contains(&&**name));
        self.rows = Some(rows.iter().map(|&name| name.to_owned()).collect());
    }

    /// Coverage is advice for the progress page only. These lines never enter the
    /// journals or the status file's clocks.
    pub(super) fn keep_with_pins(
        &mut self,
        rows: &[crate::run::release::Release],
        warnings: BTreeMap<String, String>,
        now: u64,
    ) {
        let names: Vec<_> = rows
            .iter()
            .map(|r| r.name.as_str())
            .chain(warnings.keys().map(String::as_str))
            .collect();
        self.keep(&names);
        for (name, what) in warnings {
            self.passed(
                &name,
                Some(Stands {
                    what,
                    since: None,
                    needs_somebody: false,
                }),
                None,
                None,
                now,
            );
        }
    }

    /// Where a pass left the row `name`. With no `stands`, the loop was told to stop before it
    /// knew, and what was said stands.
    pub(super) fn passed(
        &mut self,
        name: &str,
        stands: Option<Stands>,
        newest: Option<String>,
        live: Option<String>,
        now: u64,
    ) {
        let Some(stands) = stands else { return };
        let since = match stands.since {
            Some(since) => {
                self.seen.remove(name);
                since
            }
            None => *self.seen.entry(name.to_owned()).or_insert(now),
        };
        let release = LoopRelease {
            name: name.to_owned(),
            newest: newest.unwrap_or_else(|| UNKNOWN.to_owned()),
            live,
            // The words can come from a journal that an older cm wrote.
            stands: unsigned(&stands.what),
            since,
            needs_somebody: stands.needs_somebody,
        };
        self.releases.insert(name.to_owned(), release);
    }

    /// A pass that could reach no row: `rows` are all there are, and each stands on why, its
    /// versions as last known. With none, the settings named no row that reads, and what was
    /// said stands.
    pub(super) fn unprepared(&mut self, rows: Vec<(String, Stands)>, now: u64) {
        if rows.is_empty() {
            return;
        }
        let names: Vec<&str> = rows.iter().map(|(name, _)| name.as_str()).collect();
        self.keep(&names);
        for (name, stands) in rows {
            let was = self.releases.get(&name).cloned();
            let (newest, live) = was.map_or((None, None), |r| (Some(r.newest), r.live));
            self.passed(&name, Some(stands), newest, live, now);
        }
    }

    /// The whole word. None while a row has not been heard of: the API would forget what it was
    /// told of that row before.
    fn body(&self) -> Option<LoopBody> {
        let rows = self.rows.as_ref()?.iter();
        let releases: Option<Vec<_>> = rows.map(|name| self.releases.get(name).cloned()).collect();
        Some(LoopBody {
            releases: releases?,
            waits: self.waits.clone(),
        })
    }

    fn due(&self, body: &LoopBody, again: u64, now: u64) -> bool {
        (self.sent.as_ref()).is_none_or(|(sent, at)| sent != body || now.abs_diff(*at) >= again)
    }

    /// Says the word if it changed or is due again, reading `gates` first when the pass read the
    /// board. What fails is a line in the log, and the next pass tries again. A loop told to
    /// stop now does not wait for it.
    pub(super) async fn say(
        &mut self,
        epoch: &Id,
        gates: Option<Vec<String>>,
        interrupt: &mut Interrupt,
        completed: bool,
    ) {
        tokio::select! {
            () = self.tell(epoch, gates, completed) => {}
            _ = interrupt.wait(LIMIT * 3) => {}
        }
    }

    async fn tell(&mut self, epoch: &Id, gates: Option<Vec<String>>, completed: bool) {
        let mut waits_changed = false;
        if let Some(gates) = gates {
            let read = timeout(LIMIT, self.machine_waits(epoch, &gates)).await;
            let late = |_| Error::Unreachable(format!("{}s passed", LIMIT.as_secs()));
            match read.map_err(late).and_then(|read| read) {
                Ok(waits) => {
                    waits_changed = self.waits != waits;
                    self.waits = waits;
                }
                Err(error) => tracing::info!(
                    "cm run: cannot read which ship gates wait for a machine: {}",
                    one_line(error)
                ),
            }
        }
        // After a lost answer, retry with the next complete observation.
        // A worker pass can still have new machine waits to report.
        if !completed && self.sent.is_none() && !waits_changed {
            return;
        }
        let Some(body) = self.body() else { return };
        let now = tokens::now();
        // A busy pass can still report machine waits and the regular heartbeat.
        let interval = if completed { again() } else { AGAIN };
        if !self.due(&body, interval, now) {
            return;
        }
        self.sent = None;
        match send(epoch, &body).await {
            Ok(()) => self.sent = Some((body, now)),
            Err(error) => tracing::info!(
                "cm run: the API did not take where the releases stand, sending it again next \
                 pass: {}",
                one_line(error)
            ),
        }
    }

    /// Each GET opens a new pass. Even an empty report replaces the previous
    /// settings, and a lost PUT must never be replayed against a later GET.
    pub(super) async fn facts(
        &mut self,
        epoch: &Id,
        rows: &[Release],
        running: Version,
        closed: Vec<String>,
        interrupt: &mut Interrupt,
    ) -> Option<(SystemTime, api::types::Demand)> {
        let result = tokio::select! {
            biased;
            _ = interrupt.wait(Duration::MAX) => return None,
            result = Self::report(epoch, rows, &self.releases, running, closed) => result,
        };
        self.received(result)
    }

    pub(super) fn received(&mut self, result: Report) -> Option<(SystemTime, api::types::Demand)> {
        let error = match result {
            Ok(fresh) => return Some(fresh),
            Err(error) => error,
        };
        if matches!(&error, Error::Refused(api::types::Problem::Plain(p)) if p.code == api::types::ProblemPlainCode::NoPath)
            && std::mem::replace(&mut self.missing_facts_logged, true)
        {
            return None;
        }
        tracing::info!(
            "cm run: cannot report facts, trying again next pass: {}",
            one_line(error)
        );
        None
    }

    pub(super) fn start_report(
        &self,
        epoch: &Id,
        rows: Vec<Release>,
        running: Version,
        closed: Vec<String>,
    ) -> tokio::task::JoinHandle<Report> {
        let releases = self.releases.clone();
        let epoch = epoch.clone();
        tokio::spawn(async move { Self::report(&epoch, &rows, &releases, running, closed).await })
    }

    async fn report(
        epoch: &Id,
        rows: &[Release],
        releases: &BTreeMap<String, LoopRelease>,
        running: Version,
        closed: Vec<String>,
    ) -> Report {
        timeout(Duration::from_secs(120), async {
            let client = api::client_within(Some(&Token::read(epoch, "run")?), LIMIT)?;
            let pass = call!(client, get_facts, epoch.as_str())?;
            let body = release::facts::report(epoch, rows, releases, running, closed, pass).await;
            let requested = SystemTime::now();
            let demand = call!(client, put_facts, epoch.as_str(), &body)?;
            Ok((requested, demand))
        })
        .await
        .map_err(|_| Error::Unreachable("facts pass timed out".into()))?
    }

    async fn machine_waits(&self, epoch: &Id, gates: &[String]) -> Result<Vec<MachineWait>, Error> {
        let mut waits = Vec::new();
        if gates.is_empty() {
            return Ok(waits);
        }
        let client = api::client_within(Some(&Token::read(epoch, "read")?), LIMIT)?;
        for gate in gates {
            let view = call!(client, get_card, epoch.as_str(), gate)?;
            let Some(wait) = machine_wait(&view) else {
                continue;
            };
            // A note without a time counts from when the loop first saw it.
            let was = || self.waits.iter().find(|w| same(&w.card, gate));
            let since = (wait.since).or_else(|| Some(was()?.since));
            waits.push(MachineWait {
                card: gate.clone(),
                machine: format!("GitHub runner for {}", wait.checks),
                since: since.unwrap_or_else(tokens::now),
            });
        }
        // The board's order says nothing here, so it is no change.
        waits.sort_by(|a, b| a.card.cmp(&b.card));
        Ok(waits)
    }
}

/// Sent once: the next pass sends again.
async fn send(epoch: &Id, body: &LoopBody) -> Result<(), Error> {
    let client = api::client_within(Some(&Token::read(epoch, "run")?), LIMIT)?;
    call!(client, put_loop, epoch.as_str(), body).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stands(since: Option<u64>) -> Option<Stands> {
        Some(Stands {
            what: "2 of 6".to_owned(),
            since,
            needs_somebody: false,
        })
    }

    #[test]
    fn the_word_is_due_when_it_changed_or_after_ten_minutes() {
        let mut word = Word::default();
        assert_eq!(word.body(), None);
        word.keep(&[]);
        let none = word.body().unwrap();
        assert!(word.due(&none, AGAIN, 1000));
        word.sent = Some((none.clone(), 1000));
        assert!(!word.due(&none, AGAIN, 1000 + AGAIN - 1));
        assert!(word.due(&none, AGAIN, 1000 + AGAIN));
        // A clock set back does not silence it.
        assert!(word.due(&none, AGAIN, 1000 - AGAIN));
        word.keep(&["app"]);
        word.passed("app", stands(None), None, None, 1001);
        let app = word.body().unwrap();
        assert_eq!(app.releases[0].newest, "unknown");
        assert!(word.due(&app, AGAIN, 1001));
    }

    #[test]
    fn a_row_not_heard_of_holds_the_word_and_one_taken_out_is_forgotten() {
        let mut word = Word::default();
        word.keep(&["app", "tool"]);
        word.passed("app", stands(Some(5)), Some("0.1.0".to_owned()), None, 10);
        // A drain that began before this loop looked at it.
        word.passed("tool", None, None, None, 10);
        assert_eq!(word.body(), None);
        word.keep(&["app"]);
        assert_eq!(word.body().unwrap().releases.len(), 1);
    }

    #[test]
    fn a_time_nothing_kept_is_the_first_look_and_does_not_move() {
        let mut word = Word::default();
        word.keep(&["app"]);
        let since = |word: &Word| word.body().unwrap().releases[0].since;
        for now in [10, 20] {
            word.passed("app", stands(None), None, None, now);
            assert_eq!(since(&word), 10);
        }
        word.passed("app", stands(Some(25)), None, None, 30);
        assert_eq!(since(&word), 25);
        word.passed("app", stands(None), None, None, 40);
        assert_eq!(since(&word), 40);
    }

    #[test]
    fn a_pass_that_reached_no_row_keeps_the_versions_last_known() {
        let mut word = Word::default();
        word.keep(&["app"]);
        let v = |text: &str| Some(text.to_owned());
        word.passed("app", stands(Some(5)), v("0.2.0"), v("0.1.0"), 10);
        let rows = ["app", "new"].map(|name| (name.to_owned(), stands(Some(20)).unwrap()));
        word.unprepared(rows.into(), 20);
        let said = word.body().unwrap().releases;
        assert_eq!(
            (&*said[0].newest, said[0].live.as_deref()),
            ("0.2.0", Some("0.1.0"))
        );
        assert_eq!(
            (&*said[1].newest, said[1].live.as_deref()),
            ("unknown", None)
        );
        assert_eq!(said[0].since, 20);
        // The settings no longer have the first, though a journal still does not read.
        word.unprepared(vec![("new".to_owned(), stands(Some(20)).unwrap())], 30);
        let left = word.body().unwrap().releases;
        assert_eq!(left, said[1..]);
        word.unprepared(Vec::new(), 40);
        assert_eq!(word.body().unwrap().releases, left);
    }
}
