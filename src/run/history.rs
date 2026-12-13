//! Join starts to claim generations before charging an hourly slot.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use super::{CLAIM, DemandTime, HOUR, setup, started_on};
use crate::api::{
    self,
    types::{self, EventView, FormView, Receipt, StateView},
};
use crate::error::Error;
use crate::id::{Id, same};
use crate::plan::{call, with};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Working,
    Wasted,
    Reported,
    Cancelled,
}

type Claim = (String, u64);

#[derive(Default)]
pub(super) struct History {
    launches: BTreeMap<String, Claim>,
    outcomes: BTreeMap<Claim, Outcome>,
    latest: BTreeMap<String, u64>,
}

impl History {
    pub(super) fn read(events: &[types::Logged]) -> Self {
        let mut history = Self::default();
        for row in events {
            let (card, generation, outcome) = match (&row.event, &row.receipt) {
                (Some(EventView::ClaimEvent(event)), Some(Receipt::ClaimedCard(receipt))) => {
                    let card = receipt.card.to_ascii_lowercase();
                    if let Some(previous) = history.latest.insert(card.clone(), receipt.generation)
                        && previous < receipt.generation
                    {
                        // A new generation can take over an expired lease without a lapse write.
                        let old = (card.clone(), previous);
                        if history.outcomes.get(&old) == Some(&Outcome::Working) {
                            history.outcomes.insert(old, Outcome::Wasted);
                        }
                    }
                    let claim = (card, receipt.generation);
                    history
                        .launches
                        .insert(event.launch.to_ascii_lowercase(), claim.clone());
                    history.outcomes.entry(claim).or_insert(Outcome::Working);
                    continue;
                }
                (Some(EventView::ReleaseView(e)), _) => (&e.card, e.generation, Outcome::Wasted),
                (Some(EventView::LapseView(e)), _) => (&e.card, e.generation, Outcome::Wasted),
                (Some(EventView::SubmitView(e)), _) => (&e.card, e.generation, Outcome::Reported),
                (Some(EventView::VerdictView(e)), _) => (&e.card, e.generation, Outcome::Reported),
                (Some(EventView::AskView(e)), _) => (&e.card, e.generation, Outcome::Reported),
                (Some(EventView::CancelView(e)), _) => {
                    history.close_current(&e.card, Outcome::Cancelled);
                    continue;
                }
                (Some(EventView::ForceView(e)), _) => {
                    let outcome = match e.form {
                        FormView::Nothing(_) => Outcome::Wasted,
                        _ => Outcome::Cancelled,
                    };
                    history.close_current(&e.card, outcome);
                    continue;
                }
                _ => continue,
            };
            let entry = history
                .outcomes
                .entry((card.to_ascii_lowercase(), generation))
                .or_insert(outcome);
            if *entry != Outcome::Reported {
                *entry = outcome;
            }
        }
        history
    }

    fn close_current(&mut self, card: &str, outcome: Outcome) {
        let card = card.to_ascii_lowercase();
        if let Some(&generation) = self.latest.get(&card)
            && let Some(entry @ Outcome::Working) = self.outcomes.get_mut(&(card, generation))
        {
            *entry = outcome;
        }
    }

    /// A working claim can expire without another log entry. Read only unresolved
    /// claims whose starts still have a slot to charge on this lane.
    pub(super) async fn resolve_leases(
        &mut self,
        epoch: &Id,
        lane: &str,
        events: &types::Events,
        now: u64,
    ) {
        for start in recent_starts(&events.entries, lane, now) {
            let Some((card, generation)) = self.claim(start) else {
                continue;
            };
            let key = (card.clone(), *generation);
            if self.outcomes.get(&key) != Some(&Outcome::Working) {
                continue;
            }
            match standing(epoch, card).await {
                Ok(view) if view.lineage == events.lineage => {
                    // A report or release may have landed during the card read.
                    let recent = Self::read(&view.history);
                    if let Some(
                        &outcome @ (Outcome::Reported | Outcome::Wasted | Outcome::Cancelled),
                    ) = recent.outcomes.get(&key)
                    {
                        self.outcomes.insert(key, outcome);
                    } else if matches!(&view.detail.standing, StateView::ClaimView(claim)
                        if claim.generation == key.1
                            && start.launch.as_deref().is_some_and(|id| same(id, &claim.launch))
                            && (claim.cut || claim.lease_until.is_some_and(|end| end <= now)))
                    {
                        self.outcomes.insert(key, Outcome::Wasted);
                    }
                }
                Ok(_) => {
                    eprintln!("cm run: cannot check the lease of {card}: the epoch lineage changed")
                }
                Err(error) => eprintln!("cm run: cannot check the lease of {card}: {error}"),
            }
        }
    }

    fn claim(&self, start: &types::Logged) -> Option<&Claim> {
        self.launches
            .get(&start.launch.as_deref()?.to_ascii_lowercase())
    }

    pub(super) fn pending(
        &self,
        events: &[types::Logged],
        lane: &types::LaneDemand,
        demand: DemandTime,
        setups: Option<&setup::History>,
    ) -> usize {
        let pending = super::demand_pending(lane, events, demand, |id| setups?.failure(id));
        // A start can land between demand and events. A completed setup cannot
        // still be waiting to claim, even if its claim missed the snapshot.
        let unclaimed = started_on(events, &lane.lane)
            .filter(|start| {
                demand.received.saturating_sub(start.at) < CLAIM
                    && self.claim(start).is_none()
                    && !start
                        .launch
                        .as_deref()
                        .is_some_and(|id| setups.is_some_and(|s| s.completed(id)))
            })
            .count();
        pending.max(unclaimed)
    }

    pub(super) fn budget(
        &self,
        events: &[types::Logged],
        lane: &str,
        now: u64,
        limit: NonZeroUsize,
    ) -> Budget {
        let mut budget = Budget {
            limit,
            waste_expiries: Vec::new(),
            reservation_expiries: Vec::new(),
        };
        for start in recent_starts(events, lane, now) {
            let hour = start.at.saturating_add(HOUR);
            let expiry = match self.claim(start).and_then(|claim| self.outcomes.get(claim)) {
                Some(Outcome::Wasted) => {
                    budget.waste_expiries.push(hour);
                    continue;
                }
                Some(Outcome::Working) => hour,
                Some(Outcome::Reported | Outcome::Cancelled) => continue,
                None if now.saturating_sub(start.at) < CLAIM => hour,
                // Missed claims have their own three-in-a-row fault.
                None => continue,
            };
            budget.reservation_expiries.push(expiry);
        }
        budget
    }
}

async fn standing(epoch: &Id, card: &str) -> Result<types::CardView, Error> {
    call!(with(epoch, "read")?, get_card, epoch.as_str(), card)
}

fn recent_starts<'a>(
    events: &'a [types::Logged],
    lane: &'a str,
    now: u64,
) -> impl Iterator<Item = &'a types::Logged> {
    started_on(events, lane).filter(move |row| now.saturating_sub(row.at) < HOUR)
}

pub(super) struct Budget {
    limit: NonZeroUsize,
    waste_expiries: Vec<u64>,
    reservation_expiries: Vec<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CeilingRelease {
    Waste {
        until: u64,
    },
    Reservations {
        until: u64,
    },
    Mixed {
        waste_until: u64,
        reserved_until: u64,
    },
}

impl Budget {
    pub(super) fn slots(&self) -> usize {
        self.limit
            .get()
            .saturating_sub(self.waste_expiries.len() + self.reservation_expiries.len())
    }

    pub(super) fn reserve(&mut self, now: u64) {
        self.reservation_expiries.push(now.saturating_add(HOUR));
    }

    pub(super) fn hold(mut self) -> Option<(NonZeroUsize, CeilingRelease)> {
        let limit = self.limit.get();
        let waste = clearing_time(&mut self.waste_expiries, limit);
        self.reservation_expiries.extend(self.waste_expiries);
        let bound = clearing_time(&mut self.reservation_expiries, limit)?;
        let release = match waste {
            Some(until) if until == bound => CeilingRelease::Waste { until },
            Some(waste_until) => CeilingRelease::Mixed {
                waste_until,
                reserved_until: bound,
            },
            None => CeilingRelease::Reservations { until: bound },
        };
        Some((self.limit, release))
    }
}

fn clearing_time(expiries: &mut [u64], limit: usize) -> Option<u64> {
    let index = expiries.len().checked_sub(limit)?;
    let (_, time, _) = expiries.select_nth_unstable(index);
    Some(*time)
}
