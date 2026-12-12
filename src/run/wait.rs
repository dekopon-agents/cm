//! Waits age across consecutive observations by this loop process.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use super::{AGE, stamp};
use crate::api::types;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Cause {
    Ceiling {
        lane: String,
        limit: NonZeroUsize,
        reserved: bool,
    },
    Weekly {
        account: String,
        reason: Weekly,
    },
    Fault {
        lane: String,
        reason: String,
    },
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Weekly {
    Ceiling { reset: Option<i64>, refusal: String },
    Unread { failure: String, refusal: String },
}

#[derive(Clone)]
pub(super) struct Hold {
    pub cause: Cause,
    pub detail: String,
}

impl Hold {
    pub(super) fn fault(lane: &str, reason: String) -> Self {
        Self {
            cause: Cause::Fault {
                lane: lane.to_ascii_lowercase(),
                reason: reason.clone(),
            },
            detail: format!("fault: {reason}"),
        }
    }

    pub(super) fn ceiling(lane: &str, limit: NonZeroUsize, reserved: bool, until: u64) -> Self {
        let time = stamp(until);
        let detail = if reserved {
            format!(
                "hourly ceiling {limit}, slots reserved for unresolved starts, frees by {time} or as starts resolve"
            )
        } else {
            format!("hourly ceiling {limit} wasted starts, frees at {time}")
        };
        Self {
            cause: Cause::Ceiling {
                lane: lane.to_ascii_lowercase(),
                limit,
                reserved,
            },
            detail,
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
    lanes: BTreeSet<(String, Cause)>,
    unexplained: BTreeMap<Card, Age>,
    lineage: String,
    newest_write: u64,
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
        events: Option<(&str, u64)>,
        observed: Instant,
        now: u64,
        mut emit: impl FnMut(String),
    ) -> Vec<(&'a str, &'a str, u64)> {
        if let Some((lineage, newest_write)) = events {
            if self.lineage != lineage {
                *self = Self {
                    lineage: lineage.to_owned(),
                    ..Self::default()
                };
            }
            if self.newest_write != newest_write {
                self.unexplained.clear();
                self.newest_write = newest_write;
            }
        }
        let start = || Age::Waiting {
            first: observed,
            since: now,
        };
        let mut held = BTreeMap::<Cause, (&str, Group<'_>)>::new();
        let mut new_lanes = BTreeSet::new();
        let mut unexplained = BTreeMap::new();
        let mut stalls = Vec::new();
        for Waiting { lane, card, wait } in waits {
            match wait {
                Wait::InFlight => {}
                Wait::Held(hold) => {
                    let (_, group) = held
                        .entry(hold.cause.clone())
                        .or_insert_with(|| (&hold.detail, Group::default()));
                    group.lanes.insert(lane);
                    group.cards.insert(card);
                    new_lanes.insert((lane.to_ascii_lowercase(), hold.cause.clone()));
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
        for (cause, (detail, group)) in held {
            let detail = detail.lines().map(str::trim).collect::<Vec<_>>().join(" ");
            let lanes = group.lanes.into_iter().collect::<Vec<_>>();
            let changed = lanes.iter().any(|lane| {
                !self
                    .lanes
                    .contains(&(lane.to_ascii_lowercase(), cause.clone()))
            });
            let label = match &cause {
                Cause::Weekly { account, .. } => account.as_str(),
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

    #[test]
    fn a_continuous_hold_notifies_the_owner_once_with_all_three_cards() {
        let mut waits = Waits::default();
        let start = Instant::now();
        let hold = Hold {
            cause: Cause::Weekly {
                account: "codex".to_owned(),
                reason: Weekly::Ceiling {
                    reset: None,
                    refusal: String::new(),
                },
            },
            detail: "weekly ceiling 95%".to_owned(),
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
                Some(("same", elapsed)),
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
                Some(("same", 1)),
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
    fn a_hold_is_said_again_after_it_lifts_or_changes_reason() {
        let mut waits = Waits::default();
        let start = Instant::now();
        let miss = Hold::fault("build", "paused\nby a recorded fault".to_owned());
        let ceiling = Hold::ceiling("build", NonZeroUsize::MIN, false, 3600);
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
                Some(("same", 1)),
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
