//! Current holds decide stalls. The last reasons printed only silence repeated log lines.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Display;
use std::num::NonZeroUsize;
use std::time::Duration;

use super::{AGE, CLAIM, Stalls, stalls, stamp};
use crate::api::types;
use crate::id::same;

#[derive(PartialEq, Eq)]
enum Reason {
    Ceiling(NonZeroUsize, u64),
    Weekly(String),
    Fault,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Read {
    Demand,
    Events,
    Board,
}

#[derive(Default)]
pub(super) struct Notices {
    lanes: BTreeMap<String, Reason>,
    failed: BTreeSet<Read>,
    // Last event sequence seen when we told the owner. A later start can
    // already be a day old when the next complete pass sees it.
    told: BTreeMap<Cause, u64>,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Cause {
    Account(String),
    Fault(String),
}

enum Hold {
    Paused,
    Waiting(Cause),
}

#[derive(Default)]
pub(super) struct Observed<'a> {
    holds: BTreeMap<&'a str, Hold>,
    pub(super) confirmed: BTreeSet<&'a str>,
    // Include idle lanes: a start can leave a lane with no demand on the next pass.
    pub(super) accounts: BTreeMap<String, String>,
}

impl<'a> Observed<'a> {
    pub(super) fn paused(&mut self, lane: &'a str) {
        self.holds.insert(lane, Hold::Paused);
    }

    pub(super) fn fault(&mut self, lane: &'a str) {
        self.holds
            .insert(lane, Hold::Waiting(Cause::Fault(lane.to_ascii_lowercase())));
    }

    pub(super) fn weekly(&mut self, lane: &'a str, account: impl Display) {
        self.holds
            .insert(lane, Hold::Waiting(Cause::Account(account.to_string())));
    }
}

/// Only the events can say whether a previous pass actually recorded a
/// start. Neither a reserved budget slot nor an attempted send is evidence.
#[derive(Default)]
struct Starts {
    pending: BTreeMap<String, usize>,
    latest: BTreeMap<Cause, (u64, u64)>,
    through: u64,
}

impl Starts {
    fn read(events: &[types::Logged], accounts: &BTreeMap<String, String>, now: u64) -> Self {
        let mut starts = Self::default();
        let claimed: BTreeSet<_> = events
            .iter()
            .filter_map(|event| match &event.event {
                Some(types::EventView::ClaimEvent(claim)) => {
                    Some(claim.launch.to_ascii_lowercase())
                }
                _ => None,
            })
            .collect();
        for event in events {
            starts.through = starts.through.max(event.seq);
            if event.verb != types::VerbWord::Start {
                continue;
            }
            let Some(lane) = &event.lane else { continue };
            let lane = lane.to_ascii_lowercase();
            if now.saturating_sub(event.at) < CLAIM
                && let Some(id) = &event.launch
                && !claimed.contains(&id.to_ascii_lowercase())
            {
                *starts.pending.entry(lane.clone()).or_default() += 1;
            }
            let mut record = |cause| {
                let (at, seq) = starts.latest.entry(cause).or_default();
                *at = (*at).max(event.at);
                *seq = (*seq).max(event.seq);
            };
            if let Some(account) = accounts.get(&lane) {
                record(Cause::Account(account.clone()));
            }
            record(Cause::Fault(lane));
        }
        starts
    }
}

fn one_line(detail: impl Display) -> String {
    detail
        .to_string()
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
}

impl Notices {
    pub(super) fn decide<'a>(
        &mut self,
        rows: &'a [types::LaneDemand],
        events: &[types::Logged],
        observed: Observed<'a>,
        now: u64,
        uptime: Duration,
    ) -> (Stalls<'a>, Vec<String>) {
        if uptime.as_secs() < AGE {
            return (Stalls::default(), Vec::new());
        }

        let Observed {
            holds,
            confirmed,
            accounts,
        } = observed;
        let starts = Starts::read(events, &accounts, now);
        self.told.retain(|cause, through| {
            starts
                .latest
                .get(cause)
                .is_none_or(|(_, seq)| seq <= through)
        });

        let mut in_flight = confirmed;
        let mut held = BTreeMap::<&Cause, Vec<&str>>::new();
        for row in rows {
            let pending = starts
                .pending
                .get(&row.lane.to_ascii_lowercase())
                .copied()
                .unwrap_or(0);
            in_flight.extend(row.claimable.iter().take(pending).map(String::as_str));
            if let Some(Hold::Waiting(cause)) = holds.get(row.lane.as_str()) {
                for card in &row.claimable {
                    if !in_flight.contains(card.as_str()) {
                        held.entry(cause).or_default().push(card);
                    }
                }
            }
        }
        let due = stalls(rows, events, now, |row, card| {
            holds.contains_key(row.lane.as_str()) || in_flight.contains(card)
        });
        let mut lines = Vec::new();
        for (cause, cards) in held {
            let last = starts.latest.get(cause).map(|&(at, _)| at);
            if self.told.contains_key(cause) || last.is_some_and(|at| now.saturating_sub(at) < AGE)
            {
                continue;
            }
            self.told.insert(cause.clone(), starts.through);
            let reason = match cause {
                Cause::Account(account) => format!("account {account} weekly gauge"),
                Cause::Fault(lane) => format!("fault on {lane}"),
            };
            let when = last.map_or_else(
                || "No previous start".to_owned(),
                |at| format!("Last start at {}", stamp(at)),
            );
            lines.push(format!(
                "cm run: owner notice: {} holds {}. {when}.",
                one_line(reason),
                cards.join(" ")
            ));
        }
        (due, lines)
    }

    pub(super) fn read<T, E: Display>(&mut self, read: Read, result: &Result<T, E>) {
        match result {
            Ok(_) => {
                self.failed.remove(&read);
            }
            Err(error) if self.failed.insert(read) => {
                let name = match read {
                    Read::Demand => "demand",
                    Read::Events => "events",
                    Read::Board => "board",
                };
                eprintln!("cm run: {name}: {}. Skipping starts", one_line(error));
            }
            Err(_) => {}
        }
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
            eprintln!("cm run: {lane} held ({})", one_line(detail));
            self.lanes.insert(key, reason);
        }
    }

    pub(super) fn fault(&mut self, lane: &str, error: impl Display) {
        self.say(lane, Reason::Fault, format_args!("fault: {error}"));
    }

    pub(super) fn weekly(&mut self, lane: &str, account: impl Display, detail: &str) {
        self.say(
            lane,
            Reason::Weekly(account.to_string()),
            format_args!("{account} weekly gauge: {detail}"),
        );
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: u64 = 1_800_000_000;
    const UP: Duration = Duration::from_secs(AGE + 1);

    fn row(lane: &str, cards: &[&str]) -> types::LaneDemand {
        serde_json::from_value(json!({
            "lane":lane, "claimable":cards, "capacity_left":1,
            "starts_pending":0, "starts_unclaimed":0
        }))
        .unwrap()
    }

    fn write(seq: u64, at: u64) -> types::Logged {
        serde_json::from_value(json!({"seq":seq,"at":at,"actor":"test","verb":"create"})).unwrap()
    }

    fn start(seq: u64, lane: &str, at: u64) -> types::Logged {
        serde_json::from_value(json!({
            "seq":seq,"at":at,"actor":"test","verb":"start","lane":lane,"launch":format!("l-{seq}")
        }))
        .unwrap()
    }

    #[test]
    fn a_claim_clears_only_its_launch_from_pending_starts() {
        let events = [
            start(1, "one", NOW - 120),
            start(2, "ONE", NOW - 60),
            start(3, "two", NOW - 30),
            serde_json::from_value(json!({
                "seq":4, "at":NOW, "actor":"test", "verb":"claim",
                "event":{"verb":"claim","lane":"one","launch":"L-1"}
            }))
            .unwrap(),
        ];
        let starts = Starts::read(&events, &BTreeMap::new(), NOW);
        assert_eq!(starts.pending["one"], 1);
        assert_eq!(starts.pending["two"], 1);
    }

    #[test]
    fn only_unexplained_cards_stall_after_a_day_of_uptime() {
        let rows = [
            row("one", &["pending", "confirmed", "left", "last"]),
            row("two", &["old"]),
            row("paused", &["paused-card"]),
            row("broken", &["broken-card"]),
        ];
        let mut events = [
            write(1, NOW - 2 * AGE),
            start(2, "two", NOW - CLAIM),
            start(3, "ONE", NOW - CLAIM + 1),
        ];
        let observed = || {
            let mut pass = Observed::default();
            pass.confirmed.insert("confirmed");
            pass.paused("paused");
            pass.fault("broken");
            pass
        };
        let mut notices = Notices::default();
        let (due, lines) = notices.decide(
            &rows,
            &events,
            observed(),
            NOW,
            Duration::from_secs(AGE - 1),
        );
        assert!(due.cards.is_empty() && lines.is_empty());
        let (due, lines) = notices.decide(&rows, &events, observed(), NOW, UP);
        assert_eq!(
            due.cards,
            [("one", "left"), ("one", "last"), ("two", "old")]
        );
        assert_eq!(
            lines,
            ["cm run: owner notice: fault on broken holds broken-card. No previous start."]
        );
        events[0].at = NOW - AGE;
        let (due, lines) = notices.decide(&rows, &events, observed(), NOW, UP);
        assert!(due.cards.is_empty() && lines.is_empty());
    }

    #[test]
    fn account_notice_follows_starts_even_when_other_work_keeps_writing() {
        let mut rows = [
            row("one", &["a", "b"]),
            row("two", &["c"]),
            row("busy", &["queued"]),
        ];
        rows[2].capacity_left = Some(0);
        let mut events = vec![write(1, NOW - 2 * AGE), start(2, "two", NOW - AGE - 7)];
        for hour in 1..=24 {
            events.push(write(hour + 2, NOW - AGE + hour * 3600));
        }
        let observed = || {
            let mut pass = Observed::default();
            for lane in ["one", "two"] {
                pass.weekly(lane, "codex");
                pass.accounts.insert(lane.to_owned(), "codex".to_owned());
            }
            pass
        };
        let mut notices = Notices::default();
        let (due, lines) =
            notices.decide(&rows, &events, observed(), NOW, Duration::from_secs(AGE));
        assert!(due.cards.is_empty());
        assert_eq!(
            lines,
            [format!(
                "cm run: owner notice: account codex weekly gauge holds a b c. Last start at {}.",
                stamp(NOW - AGE - 7)
            )]
        );
        events.push(start(27, "busy", NOW));
        assert!(
            notices
                .decide(&rows, &events, observed(), NOW, UP)
                .1
                .is_empty()
        );
        events.push(start(28, "ONE", NOW));
        rows[0].claimable.clear();
        rows[1].claimable.push("d".to_owned());
        events.push(write(29, NOW + AGE - 1));
        let (due, lines) = notices.decide(&rows, &events, observed(), NOW + AGE - 1, UP);
        assert!(due.cards.is_empty() && lines.is_empty());
        let (due, lines) = notices.decide(&rows, &events, observed(), NOW + AGE, UP);
        assert!(due.cards.is_empty());
        assert_eq!(
            lines,
            [format!(
                "cm run: owner notice: account codex weekly gauge holds c d. Last start at {}.",
                stamp(NOW)
            )]
        );
        let mut restarted = Notices::default();
        assert!(
            restarted
                .decide(&rows, &events, observed(), NOW + AGE, Duration::ZERO)
                .1
                .is_empty()
        );
        assert_eq!(
            restarted
                .decide(&rows, &events, observed(), NOW + 2 * AGE, UP)
                .1,
            lines
        );
    }

    #[test]
    fn fault_wording_and_empty_demand_do_not_rearm_a_notice() {
        let rows = [row("One", &["a"]), row("two", &["b"])];
        let observed = || {
            let mut pass = Observed::default();
            pass.fault("One");
            pass.fault("two");
            pass
        };
        let mut events = vec![write(1, NOW - 2 * AGE)];
        let mut notices = Notices::default();
        notices.fault("One", "missing configuration");
        let (due, lines) = notices.decide(&rows, &events, observed(), NOW, UP);
        assert!(due.cards.is_empty());
        assert_eq!(lines.len(), 2);
        notices.demand(&[]);
        notices.decide(&[], &events, Observed::default(), NOW, UP);
        notices.fault("ONE", "different problem");
        assert!(
            notices
                .decide(&rows, &events, observed(), NOW, UP)
                .1
                .is_empty()
        );
        // Even if the first complete snapshot after a start comes a day later.
        events.push(start(2, "one", NOW));
        let (_, lines) = notices.decide(&rows, &events, observed(), NOW + AGE + 1, UP);
        assert_eq!(
            lines,
            [format!(
                "cm run: owner notice: fault on one holds a. Last start at {}.",
                stamp(NOW)
            )]
        );
    }
}
