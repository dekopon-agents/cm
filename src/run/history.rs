//! Join starts to claim generations before charging an hourly slot.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;

use tracing::Instrument;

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
                        FormView::CancelForm(_) | FormView::ShipForm(_) => Outcome::Cancelled,
                        FormView::ResetForm(_) => continue,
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
            let lease = tracing::info_span!("lease", lane, card, launch = start.launch.as_deref());
            match standing(epoch, card).instrument(lease).await {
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
                    tracing::info!(
                        lane,
                        card,
                        launch = start.launch.as_deref(),
                        "cm run: cannot check the lease of {card}: the epoch lineage changed"
                    )
                }
                Err(error) => tracing::info!(
                    lane,
                    card,
                    launch = start.launch.as_deref(),
                    "cm run: cannot check the lease of {card}: {error}"
                ),
            }
        }
    }

    fn claim(&self, start: &types::Logged) -> Option<&Claim> {
        self.launches
            .get(&start.launch.as_deref()?.to_ascii_lowercase())
    }

    pub(super) fn claimed_card(&self, launch: &str) -> Option<&str> {
        self.launches.get(launch).map(|(card, _)| card.as_str())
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
        demand: DemandTime,
        limit: NonZeroUsize,
        setups: &setup::History,
    ) -> Budget {
        let mut budget = Budget {
            limit,
            expiries: Vec::new(),
        };
        for start in recent_starts(events, lane, demand.received) {
            match self.claim(start).and_then(|claim| self.outcomes.get(claim)) {
                Some(Outcome::Reported | Outcome::Cancelled) => continue,
                Some(Outcome::Working | Outcome::Wasted) => {}
                None => {
                    // Missed claims have their own three-in-a-row fault.
                    let failure = start.launch.as_deref().and_then(|id| setups.failure(id));
                    if demand.received.saturating_sub(start.at) >= CLAIM
                        || demand.failed_before_claim(failure)
                    {
                        continue;
                    }
                }
            }
            budget.reserve(start.at);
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
    expiries: Vec<u64>,
}

impl Budget {
    pub(super) fn slots(&self) -> usize {
        self.limit.get().saturating_sub(self.expiries.len())
    }

    pub(super) fn reserve(&mut self, now: u64) {
        self.expiries.push(now.saturating_add(HOUR));
    }

    pub(super) fn hold(mut self) -> Option<(NonZeroUsize, u64)> {
        // A lower limit can leave several starts over budget. Count down
        // to the first expiry that actually leaves a slot free.
        let index = self.expiries.len().checked_sub(self.limit.get())?;
        let (_, until, _) = self.expiries.select_nth_unstable(index);
        Some((self.limit, *until))
    }
}
