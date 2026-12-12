//! Waits age across consecutive observations by this loop process.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use super::{AGE, gauge::Weekly, history::CeilingRelease, stamp};
use crate::api::types;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Cause {
    Ceiling { lane: String, limit: NonZeroUsize },
    Weekly { account: String, reason: Weekly },
    Fault { lane: String, reason: String },
    SharedFault(SharedFault),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SharedFault {
    Events,
    Board,
    Configuration,
}

impl SharedFault {
    fn label(self) -> &'static str {
        match self {
            Self::Events => "events",
            Self::Board => "board",
            Self::Configuration => "configuration",
        }
    }
}

#[derive(Clone)]
pub(super) struct Hold {
    pub cause: Cause,
    pub detail: String,
    pub release: Option<CeilingRelease>,
}

impl Hold {
    pub(super) fn shared_fault(operation: SharedFault, reason: String) -> Self {
        Self {
            detail: format!("fault: {reason}"),
            cause: Cause::SharedFault(operation),
            release: None,
        }
    }

    pub(super) fn fault(lane: &str, reason: String) -> Self {
        Self {
            cause: Cause::Fault {
                lane: lane.to_ascii_lowercase(),
                reason: reason.clone(),
            },
            detail: format!("fault: {reason}"),
            release: None,
        }
    }

    pub(super) fn ceiling(lane: &str, limit: NonZeroUsize, release: CeilingRelease) -> Self {
        let detail = match release {
            CeilingRelease::Waste { until } => {
                format!(
                    "hourly ceiling {limit} wasted starts, frees at {}",
                    stamp(until)
                )
            }
            CeilingRelease::Reservations { until } => format!(
                "hourly ceiling {limit}, slots reserved for unresolved starts, frees by {} or as starts resolve",
                stamp(until)
            ),
            CeilingRelease::Mixed {
                waste_until,
                reserved_until,
            } => format!(
                "hourly ceiling {limit} wasted starts, waste frees at {}, reservations may hold until {}",
                stamp(waste_until),
                stamp(reserved_until)
            ),
        };
        Self {
            cause: Cause::Ceiling {
                lane: lane.to_ascii_lowercase(),
                limit,
            },
            detail,
            release: Some(release),
        }
    }
}

pub(super) enum Wait<'a> {
    InFlight,
    Held(&'a Hold),
    Unexplained,
}

pub(super) struct Waiting<'a> {
    pub lane: &'a str,
    pub card: &'a str,
    pub wait: Wait<'a>,
}

type Card = (String, String);

enum Age {
    Waiting { first: Instant, since: u64 },
    Notified,
}

impl Age {
    fn since(&self, now: Instant) -> Option<u64> {
        match *self {
            Self::Waiting { first, since }
                if now.duration_since(first) > Duration::from_secs(AGE) =>
            {
                Some(since)
            }
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct Waits {
    holds: BTreeMap<Cause, Age>,
    lanes: BTreeMap<(String, Cause), Option<CeilingRelease>>,
    unexplained: BTreeMap<Card, Age>,
    lineage: String,
    last_seq: Option<u64>,
}

#[derive(Default)]
struct Group<'a> {
    lanes: BTreeSet<&'a str>,
    cards: BTreeSet<&'a str>,
}

impl Waits {
    pub(super) fn observe<'a>(
        &mut self,
        waits: impl IntoIterator<Item = Waiting<'a>>,
        events: Option<&types::Events>,
        observed: Instant,
        now: u64,
        mut emit: impl FnMut(String),
    ) -> Vec<(&'a str, &'a str, u64)> {
        if let Some(events) = events {
            self.read_changes(events);
        }
        let start = || Age::Waiting {
            first: observed,
            since: now,
        };
        let mut held = BTreeMap::<Cause, (&Hold, Group<'_>)>::new();
        let mut new_lanes = BTreeMap::new();
        let mut unexplained = BTreeMap::new();
        let mut stalls = Vec::new();
        for Waiting { lane, card, wait } in waits {
            match wait {
                Wait::InFlight => {}
                Wait::Held(hold) => {
                    let cause = self.hold_cause(&hold.cause);
                    let (_, group) = held
                        .entry(cause.clone())
                        .or_insert_with(|| (hold, Group::default()));
                    group.lanes.insert(lane);
                    group.cards.insert(card);
                    new_lanes.insert((lane.to_ascii_lowercase(), cause.clone()), hold.release);
                }
                Wait::Unexplained => {
                    let key = card_key(lane, card);
                    let age = self.unexplained.remove(&key).unwrap_or_else(start);
                    if let Some(since) = age.since(observed) {
                        stalls.push((lane, card, since));
                    }
                    unexplained.insert(key, age);
                }
            }
        }
        self.unexplained = unexplained;
        let mut holds = BTreeMap::new();
        for (cause, (hold, group)) in held {
            let detail = hold
                .detail
                .lines()
                .map(str::trim)
                .collect::<Vec<_>>()
                .join(" ");
            let lanes = group.lanes.into_iter().collect::<Vec<_>>();
            let changed = lanes.iter().any(|lane| {
                self.lanes.get(&(lane.to_ascii_lowercase(), cause.clone())) != Some(&hold.release)
            });
            let label = match &cause {
                Cause::Weekly { account, .. } => account.as_str(),
                Cause::SharedFault(operation) => operation.label(),
                Cause::Ceiling { .. } | Cause::Fault { .. } => {
                    lanes.first().copied().unwrap_or_default()
                }
            };
            if changed {
                emit(format!(
                    "cm run: {label} held ({detail}), lanes {}",
                    lanes.join(", ")
                ));
            }
            let mut age = self.holds.remove(&cause).unwrap_or_else(start);
            if age.since(observed).is_some() {
                let cards = group.cards.into_iter().collect::<Vec<_>>().join(", ");
                emit(format!(
                    "cm run: owner notice: {label} held for more than a day ({detail}), lanes {}. Cards {cards}",
                    lanes.join(", ")
                ));
                age = Age::Notified;
            }
            holds.insert(cause, age);
        }
        self.holds = holds;
        self.lanes = new_lanes;
        stalls
    }

    fn hold_cause<'a>(&'a self, current: &'a Cause) -> &'a Cause {
        let Cause::Weekly { account, reason } = current else {
            return current;
        };
        // Use the first reset as the anchor for this hold. A sequence of
        // small adjustments cannot move the same hold into the next week.
        self.holds
            .keys()
            .find(|cause| {
                matches!(cause, Cause::Weekly { account: previous, reason: since }
                if account == previous && reason.continues(since))
            })
            .unwrap_or(current)
    }

    fn read_changes(&mut self, events: &types::Events) {
        if self.lineage != events.lineage {
            *self = Self {
                lineage: events.lineage.clone(),
                ..Self::default()
            };
        }
        // A card can be taken and returned between demand snapshots. Age only
        // through uninterrupted observations of that card.
        if !self.unexplained.is_empty() {
            let mut changed = BTreeSet::new();
            let new = events
                .entries
                .iter()
                .rev()
                .take_while(|row| self.last_seq.is_none_or(|last| row.seq > last));
            for row in new {
                use types::Receipt;
                let card = match &row.receipt {
                    Some(Receipt::Created(e)) => Some(&e.card),
                    Some(Receipt::ClaimedCard(e)) => Some(&e.card),
                    Some(Receipt::Lapsed(e)) => Some(&e.card),
                    Some(Receipt::Released(e)) => Some(&e.card),
                    Some(Receipt::Asked(e)) => Some(&e.card),
                    Some(Receipt::Submitted(e)) => Some(&e.card),
                    Some(Receipt::Judged(e)) => Some(&e.card),
                    Some(Receipt::Edited(e)) => Some(&e.card),
                    Some(Receipt::Repinned(e)) => Some(&e.card),
                    Some(Receipt::Forced(e)) => Some(&e.card),
                    Some(Receipt::Cancelled(e)) => {
                        changed.extend(e.cards.iter().map(|card| card.to_ascii_lowercase()));
                        None
                    }
                    Some(
                        Receipt::CappedBugs(_)
                        | Receipt::Filed(_)
                        | Receipt::Noted(_)
                        | Receipt::Restored(_),
                    )
                    | None => None,
                };
                changed.extend(card.into_iter().map(|card| card.to_ascii_lowercase()));
                changed.extend(row.opened.iter().map(|card| card.to_ascii_lowercase()));
            }
            self.unexplained
                .retain(|(_, card), _| !changed.contains(card));
        }
        self.last_seq = events.entries.last().map(|row| row.seq);
    }

    pub(super) fn stalled(&mut self, lane: &str, card: &str) {
        self.unexplained.insert(card_key(lane, card), Age::Notified);
    }

    pub(super) fn unread(&mut self) {
        // An unread pass cannot witness uninterrupted demand. Keep the last
        // announced reasons so a transient read error won't repeat those lines.
        self.holds.retain(|_, age| matches!(age, Age::Notified));
        self.unexplained.clear();
    }
}

fn card_key(lane: &str, card: &str) -> Card {
    (lane.to_ascii_lowercase(), card.to_ascii_lowercase())
}

pub(super) fn newest_write(events: &[types::Logged]) -> u64 {
    events
        .iter()
        .filter(|e| e.verb != types::VerbWord::Start)
        .map(|e| e.at)
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn events(lineage: &str, entries: &[Value]) -> types::Events {
        serde_json::from_value(json!({"lineage": lineage, "page": "all", "entries": entries}))
            .unwrap()
    }

    #[test]
    fn a_continuous_hold_notifies_the_owner_once_with_all_three_cards() {
        let mut waits = Waits::default();
        let start = Instant::now();
        let hold = Hold {
            cause: Cause::Weekly {
                account: "codex".to_owned(),
                reason: Weekly::Ceiling {
                    reset: None,
                    refusal: None,
                },
            },
            detail: "weekly ceiling 95%".to_owned(),
            release: None,
        };
        let mut messages = Vec::new();
        for elapsed in [0, AGE, AGE + 1, AGE * 2] {
            let cards = [("one", "first"), ("one", "second"), ("two", "third")];
            let stalls = waits.observe(
                cards.into_iter().map(|(lane, card)| Waiting {
                    lane,
                    card,
                    wait: Wait::Held(&hold),
                }),
                None,
                start + Duration::from_secs(elapsed),
                elapsed,
                |line| messages.push(line),
            );
            assert!(stalls.is_empty());
            assert_eq!(messages.len(), if elapsed <= AGE { 1 } else { 2 });
        }
        assert!(messages[1].contains("owner notice: codex held"));
        assert!(messages[1].contains("weekly ceiling 95%"));
        assert!(messages[1].contains("first, second, third"));
    }

    #[test]
    fn each_shared_fault_groups_three_lanes_in_one_owner_notice() {
        for operation in [
            SharedFault::Events,
            SharedFault::Board,
            SharedFault::Configuration,
        ] {
            let mut waits = Waits::default();
            let start = Instant::now();
            let hold = Hold::shared_fault(operation, "the read failed".to_owned());
            let mut messages = Vec::new();
            for elapsed in [0, AGE, AGE + 1, 2 * AGE] {
                let stalls = waits.observe(
                    [("build", "first"), ("review", "second"), ("ship", "third")].map(
                        |(lane, card)| Waiting {
                            lane,
                            card,
                            wait: Wait::Held(&hold),
                        },
                    ),
                    None,
                    start + Duration::from_secs(elapsed),
                    elapsed,
                    |line| messages.push(line),
                );
                assert!(stalls.is_empty());
                assert_eq!(messages.len(), if elapsed <= AGE { 1 } else { 2 });
            }
            assert!(messages[1].contains(&format!("owner notice: {} held", operation.label())));
            assert!(messages[1].contains("fault: the read failed"));
            assert!(messages[1].contains("lanes build, review, ship. Cards first, second, third"));
        }
    }

    #[test]
    fn only_continuous_unexplained_waits_file_and_failed_writes_retry() {
        let mut waits = Waits::default();
        let start = Instant::now();
        let sample = |waits: &mut Waits, elapsed, choice| {
            waits.observe(
                [Waiting {
                    lane: "build",
                    card: "card",
                    wait: choice,
                }],
                None,
                start + Duration::from_secs(elapsed),
                2 * AGE + elapsed,
                |_| {},
            )
        };
        assert!(sample(&mut waits, 0, Wait::Unexplained).is_empty());
        assert!(sample(&mut waits, AGE, Wait::Unexplained).is_empty());
        assert!(sample(&mut waits, AGE + 1, Wait::InFlight).is_empty());
        assert!(sample(&mut waits, AGE + 2, Wait::Unexplained).is_empty());
        waits.unread();
        assert!(sample(&mut waits, 2 * AGE + 3, Wait::Unexplained).is_empty());
        let stalled = sample(&mut waits, 3 * AGE + 4, Wait::Unexplained);
        assert_eq!(stalled, [("build", "card", 4 * AGE + 3)]);
        assert_eq!(sample(&mut waits, 3 * AGE + 5, Wait::Unexplained), stalled);
        waits.stalled("build", "card");
        assert!(sample(&mut waits, 3 * AGE + 6, Wait::Unexplained).is_empty());

        let mut restarted = Waits::default();
        assert!(sample(&mut restarted, 5 * AGE, Wait::Unexplained).is_empty());
    }

    #[test]
    fn unrelated_writes_and_a_successful_stall_leave_other_cards_due() {
        let mut waits = Waits::default();
        let start = Instant::now();
        let sample = |waits: &mut Waits, elapsed, events: &types::Events| {
            waits.observe(
                ["first", "second"].map(|card| Waiting {
                    lane: "build",
                    card,
                    wait: Wait::Unexplained,
                }),
                Some(events),
                start + Duration::from_secs(elapsed),
                elapsed,
                |_| {},
            )
        };

        let mut entries = Vec::new();
        assert!(sample(&mut waits, 0, &events("same", &entries)).is_empty());
        for (seq, elapsed) in [(1, AGE / 2), (2, AGE)] {
            entries.push(
                json!({"seq": seq, "at": elapsed, "actor": "worker", "verb": "release",
                "receipt": {"kind": "released", "card": "unrelated"}, "opened": []}),
            );
            assert!(sample(&mut waits, elapsed, &events("same", &entries)).is_empty());
        }
        assert_eq!(
            sample(&mut waits, AGE + 1, &events("same", &entries)),
            [("build", "first", 0), ("build", "second", 0)]
        );
        waits.stalled("build", "first");
        entries.push(
            json!({"seq": 3, "at": AGE + 1, "actor": "run", "verb": "file",
            "event": {"verb": "file", "filing": {"kind": "stall", "card": "first"},
                "reason": "past a day"},
            "receipt": {"kind": "filed", "bug": "bug-stall"}, "opened": ["bug-stall"]}),
        );
        assert_eq!(
            sample(&mut waits, AGE + 2, &events("same", &entries)),
            [("build", "second", 0)]
        );
        entries.push(
            json!({"seq": 4, "at": AGE + 3, "actor": "worker", "verb": "claim",
            "event": {"verb": "claim", "lane": "build", "launch": "by-hand"},
            "receipt": {"kind": "claimed", "card": "SECOND", "generation": 1}, "opened": []}),
        );
        entries.push(
            json!({"seq": 5, "at": AGE + 3, "actor": "worker", "verb": "release",
            "receipt": {"kind": "released", "card": "SECOND"}, "opened": []}),
        );
        assert!(sample(&mut waits, AGE + 3, &events("same", &entries)).is_empty());
        assert_eq!(
            sample(&mut waits, 2 * AGE + 4, &events("same", &entries)),
            [("build", "second", AGE + 3)]
        );
        assert!(sample(&mut waits, 2 * AGE + 5, &events("restored", &[])).is_empty());
    }

    #[test]
    fn a_hold_is_said_again_after_it_lifts_or_changes_reason() {
        let mut waits = Waits::default();
        let start = Instant::now();
        let miss = Hold::fault("build", "paused\nby a recorded fault".to_owned());
        let ceiling = Hold::ceiling(
            "build",
            NonZeroUsize::MIN,
            CeilingRelease::Waste { until: 3600 },
        );
        let mut messages = Vec::new();
        for wait in [
            Wait::Held(&miss),
            Wait::Held(&miss),
            Wait::Held(&ceiling),
            Wait::Held(&ceiling),
            Wait::InFlight,
            Wait::Held(&ceiling),
        ] {
            waits.observe(
                [Waiting {
                    lane: "build",
                    card: "card",
                    wait,
                }],
                None,
                start,
                2,
                |line| messages.push(line),
            );
        }
        assert_eq!(messages.len(), 3);
        assert!(messages[0].contains("paused by a recorded fault"));
        assert!(messages[1].contains("hourly ceiling"));
        assert_eq!(messages[1], messages[2]);
    }
}
