//! Join starts to claim generations for card selection and hourly accounting.

use std::collections::{BTreeMap, BTreeSet};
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
pub(super) enum Outcome {
    Working,
    Wasted,
    Reported,
    Cancelled,
}

pub(super) type Claim = (String, u64);

/// A standing can rule out a claim whose closing event names only its parent.
/// Only the card's history can also settle its hourly charge.
#[derive(Default)]
pub(super) struct Settled {
    lineage: String,
    by_launch: BTreeMap<String, (u64, Option<Outcome>)>,
}

pub(super) enum Standing {
    OtherLineage,
    Open(types::StateViewClaimView, Vec<types::Logged>),
    Over(Option<Outcome>),
}

impl Settled {
    pub(super) fn refresh(&mut self, lineage: &str, history: &History) {
        if self.lineage != lineage {
            self.by_launch.clear();
            lineage.clone_into(&mut self.lineage);
        }
        self.by_launch.retain(|launch, (generation, _)| {
            history
                .working(launch)
                .is_some_and(|(_, g)| g == generation)
        });
    }

    pub(super) fn contains(&self, launch: &str) -> bool {
        self.by_launch.contains_key(&launch.to_ascii_lowercase())
    }

    pub(super) async fn check(
        &mut self,
        epoch: &Id,
        launch: &str,
        key: &Claim,
    ) -> Result<Standing, Error> {
        let launch = launch.to_ascii_lowercase();
        if let Some((_, outcome)) = self.by_launch.get(&launch) {
            return Ok(Standing::Over(*outcome));
        }
        let view = standing(epoch, &key.0).await?;
        if view.lineage != self.lineage {
            return Ok(Standing::OtherLineage);
        }
        if let StateView::ClaimView(open) = view.detail.standing
            && open.generation == key.1
            && same(&open.launch, &launch)
        {
            return Ok(Standing::Open(open, view.history));
        }
        let outcome = History::recorded(&view.history, key);
        self.by_launch.insert(launch, (key.1, outcome));
        Ok(Standing::Over(outcome))
    }
}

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
                (_, Some(Receipt::Cancelled(receipt))) => {
                    for card in &receipt.cards {
                        history.close_current(card, Outcome::Cancelled);
                    }
                    continue;
                }
                (Some(EventView::CancelView(e)), _) => {
                    history.close_current(&e.card, Outcome::Cancelled);
                    continue;
                }
                (_, Some(Receipt::Restored(_))) => {
                    for outcome in history.outcomes.values_mut() {
                        if *outcome == Outcome::Working {
                            *outcome = Outcome::Wasted;
                        }
                    }
                    continue;
                }
                (Some(EventView::ForceView(e)), _) => {
                    let outcome = match e.form {
                        FormView::Nothing(_) => Outcome::Wasted,
                        FormView::CancelForm(_) => Outcome::Cancelled,
                        FormView::ShipForm(_) => Outcome::Reported,
                        // Resume and continue act on a card held at a gate or a cap, never on
                        // a working generation, so neither closes a Working entry.
                        FormView::ResetForm(_)
                        | FormView::ResumeForm(_)
                        | FormView::ContinueForm(_) => continue,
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

    fn recorded(events: &[types::Logged], key: &Claim) -> Option<Outcome> {
        Self::read(events)
            .outcomes
            .get(key)
            .copied()
            .filter(|outcome| *outcome != Outcome::Working)
    }

    /// A working claim can expire without another log entry. Read only unresolved
    /// claims whose starts still have a slot to charge on this lane.
    pub(super) async fn resolve_leases(
        &mut self,
        epoch: &Id,
        lane: &str,
        events: &types::Events,
        now: u64,
        settled: &mut Settled,
    ) {
        for start in recent_starts(&events.entries, lane, now) {
            let Some(launch) = start.launch.as_deref() else {
                continue;
            };
            let Some(key) = self.working(launch) else {
                continue;
            };
            let card = key.0.as_str();
            let lease = tracing::info_span!("lease", lane, card, launch);
            let outcome = match settled.check(epoch, launch, key).instrument(lease).await {
                Ok(Standing::Over(outcome)) => outcome,
                Ok(Standing::Open(claim, history)) => {
                    // A report or release may have landed during the card read.
                    Self::recorded(&history, key)
                        .or_else(|| lapsed(&claim, now).then_some(Outcome::Wasted))
                }
                Ok(Standing::OtherLineage) => {
                    tracing::info!(
                        lane,
                        card,
                        launch,
                        "cm run: cannot check the lease of {card}: the epoch lineage changed"
                    );
                    continue;
                }
                Err(error) => {
                    tracing::info!(
                        lane,
                        card,
                        launch,
                        "cm run: cannot check the lease of {card}: {error}"
                    );
                    continue;
                }
            };
            if let Some(outcome) = outcome {
                self.outcomes.insert(key.clone(), outcome);
            }
        }
    }

    fn claim(&self, start: &types::Logged) -> Option<&Claim> {
        self.launches
            .get(&start.launch.as_deref()?.to_ascii_lowercase())
    }

    pub(super) fn generation(&self, card: &str) -> u64 {
        self.latest
            .get(&card.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn claimed_card(&self, launch: &str) -> Option<&str> {
        self.launches.get(launch).map(|(card, _)| card.as_str())
    }

    /// The card and generation of a launch's claim that no event has closed.
    pub(super) fn working(&self, launch: &str) -> Option<&Claim> {
        self.launches
            .get(&launch.to_ascii_lowercase())
            .filter(|claim| self.outcomes.get(claim) == Some(&Outcome::Working))
    }

    pub(super) fn cancelled(&self) -> impl Iterator<Item = &str> {
        self.launches.iter().filter_map(|(launch, claim)| {
            (self.outcomes.get(claim) == Some(&Outcome::Cancelled)).then_some(launch.as_str())
        })
    }

    pub(super) fn pending(
        &self,
        events: &[types::Logged],
        lane: &types::LaneDemand,
        demand: DemandTime,
        setups: Option<&setup::History>,
    ) -> usize {
        let pending = super::demand_pending(lane, events, demand, |id| setups?.stopped(id));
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

    /// A working claim on a card still listed in demand arrived between
    /// reads. Claims absent from the list already used their capacity. The caller cuts
    /// `cards` to `room`, once it has passed over any it can't start.
    pub(super) fn candidates<'a>(
        &self,
        lane: &'a types::LaneDemand,
        (events, demand): (&[types::Logged], DemandTime),
        pending: usize,
        targets: &Targets,
        eligible: impl Fn(&str) -> bool,
        stopped_before_claim: impl Fn(&str) -> bool,
    ) -> Candidates<'a> {
        let mut newly_closed = 0;
        let mut reserved = BTreeSet::new();
        let mut unclaimed = BTreeSet::new();
        for start in started_on(events, &lane.lane)
            .filter(|start| demand.received.saturating_sub(start.at) < CLAIM)
        {
            let Some(id) = &start.launch else {
                continue;
            };
            let id = id.to_ascii_lowercase();
            if let Some(claim) = self.launches.get(&id) {
                let (card, _) = claim;
                if !lane.claimable.iter().any(|name| same(name, card)) {
                    continue;
                }
                if self.outcomes.get(claim) == Some(&Outcome::Working) {
                    reserved.insert(card.as_str());
                } else if targets.by_launch.contains_key(&id) {
                    // Our pending start both claimed and finished since the
                    // last pass. Older endings cannot explain a pending slot.
                    newly_closed += 1;
                }
            } else if !stopped_before_claim(&id) {
                unclaimed.insert(id);
            }
        }

        let working = reserved.len();
        let capacity = lane.capacity_left.unwrap_or(0) as usize;
        let capacity = capacity.saturating_sub(working);
        let mut unknown = pending;
        let mut missing = pending.saturating_sub(unclaimed.len());
        for (id, target) in &targets.by_launch {
            if unknown == 0 {
                break;
            }
            // An unanswered send needs a start event to confirm it.
            if target.state != TargetState::Confirmed
                || !same(&target.lane, &lane.lane)
                || stopped_before_claim(id)
            {
                continue;
            }
            if !unclaimed.contains(id) {
                if missing == 0 {
                    continue;
                }
                missing -= 1;
            }
            reserved.insert(&target.card);
            unknown -= 1;
        }
        // Only slots unexplained by both events and remembered starts can
        // be stale. An earlier release may predate a new start for that card.
        let stale = (working + newly_closed).min(missing);
        let room = capacity.saturating_sub(pending - stale);
        // Stalls must see the same reservations, even beyond the last free slot.
        let mut in_flight = Vec::new();
        let mut cards = Vec::new();
        unknown -= stale;
        // Charging an unknown start to the head reserves room, but it could
        // still claim any named card on this lane.
        let unknown_target = unknown > 0;
        for card in lane.claimable.iter().map(String::as_str) {
            let key = card.to_ascii_lowercase();
            if reserved.contains(key.as_str()) {
                in_flight.push(card);
            } else if unknown > 0 {
                unknown -= 1;
                in_flight.push(card);
            } else if room > 0 && eligible(card) {
                cards.push(card);
            }
        }
        Candidates {
            cards,
            room,
            in_flight,
            unknown_target,
        }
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
                    let stopped = start.launch.as_deref().and_then(|id| setups.stopped(id));
                    if demand.received.saturating_sub(start.at) >= CLAIM
                        || demand.stopped_before_claim(stopped)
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

/// What a lane's demand leaves to start.
pub(super) struct Candidates<'a> {
    /// Every card that may start, in the lane's order, or none without a free slot.
    pub(super) cards: Vec<&'a str>,
    /// The free slots.
    pub(super) room: usize,
    pub(super) in_flight: Vec<&'a str>,
    /// A pending start could be any of the lane's cards.
    pub(super) unknown_target: bool,
}

fn lapsed(claim: &types::StateViewClaimView, now: u64) -> bool {
    claim.cut || claim.lease_until.is_some_and(|end| end <= now)
}

/// A restart between claim and report can leave a claimable bug working.
/// Check the lease again because demand can predate another worker's claim.
pub(super) async fn claim_lapsed(epoch: &Id, lineage: &str, card: &str) -> bool {
    match standing(epoch, card).await {
        Ok(view) => {
            view.lineage == lineage
                && view.line.waits_on.is_empty()
                && matches!(&view.detail.standing, StateView::ClaimView(claim)
                    if lapsed(claim, crate::tokens::now()))
        }
        Err(error) => {
            tracing::info!("cm run: cannot check the lease of {card}: {error}");
            false
        }
    }
}

pub(super) async fn standing(epoch: &Id, card: &str) -> Result<types::CardView, Error> {
    call!(with(epoch, "read")?, get_card, epoch.as_str(), card)
}

fn recent_starts<'a>(
    events: &'a [types::Logged],
    lane: &'a str,
    now: u64,
) -> impl Iterator<Item = &'a types::Logged> {
    started_on(events, lane).filter(move |row| now.saturating_sub(row.at) < HOUR)
}

/// Match pending slots to requested cards, including across loop restarts.
#[derive(Default)]
pub(super) struct Targets {
    lineage: String,
    by_launch: BTreeMap<String, Target>,
}

struct Target {
    lane: String,
    at: u64,
    card: String,
    state: TargetState,
}

#[derive(PartialEq, Eq)]
enum TargetState {
    Attempted,
    Confirmed,
    Claimed,
}

impl Targets {
    pub(super) fn remember(&mut self, launch: &Id, lane: &str, card: &str, now: u64) {
        self.by_launch.insert(
            launch.to_string(),
            Target {
                lane: lane.to_owned(),
                at: now,
                card: card.to_ascii_lowercase(),
                state: TargetState::Attempted,
            },
        );
    }

    pub(super) fn confirm(&mut self, launch: &Id) {
        if let Some(target) = self.by_launch.get_mut(launch.as_str()) {
            target.state = TargetState::Confirmed;
        }
    }

    pub(super) fn refresh(
        &mut self,
        events: &types::Events,
        now: u64,
        recover: impl Fn(&str) -> Option<String>,
    ) {
        if self.lineage != events.lineage {
            self.by_launch.clear();
            self.lineage.clone_from(&events.lineage);
        }
        // Keep a newly observed claim for just this pass to reconcile demand.
        self.by_launch
            .retain(|_, target| target.state != TargetState::Claimed);
        for event in &events.entries {
            if let Some(EventView::ClaimEvent(claim)) = &event.event
                && let Some(target) = self.by_launch.get_mut(&claim.launch.to_ascii_lowercase())
            {
                target.state = TargetState::Claimed;
            } else if event.verb == types::VerbWord::Start
                && let Some(id) = &event.launch
            {
                let key = id.to_ascii_lowercase();
                if let Some(target) = self.by_launch.get_mut(&key) {
                    target.at = event.at;
                    target.state = TargetState::Confirmed;
                } else if now.saturating_sub(event.at) < CLAIM
                    && let Some(lane) = &event.lane
                    && let Some(card) = recover(&key)
                {
                    self.by_launch.insert(
                        key,
                        Target {
                            lane: lane.clone(),
                            at: event.at,
                            card: card.to_ascii_lowercase(),
                            state: TargetState::Confirmed,
                        },
                    );
                }
            }
        }
        self.by_launch
            .retain(|_, target| now.saturating_sub(target.at) < CLAIM);
    }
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

    pub(super) fn hold(&mut self) -> Option<(NonZeroUsize, u64)> {
        // A lower limit can leave several starts over budget. Count down
        // to the first expiry that actually leaves a slot free.
        let index = self.expiries.len().checked_sub(self.limit.get())?;
        let (_, until, _) = self.expiries.select_nth_unstable(index);
        Some((self.limit, *until))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::UNIX_EPOCH;

    fn start_events() -> types::Events {
        serde_json::from_value(json!({
            "lineage": "original", "page": "all",
            "entries": [{"seq": 1, "at": 100, "actor": "run", "verb": "start",
                         "lane": "build", "launch": "LOCAL"}]
        }))
        .unwrap()
    }

    fn select(targets: &mut Targets, events: &types::Events, received: u64) -> Vec<String> {
        let lane: types::LaneDemand = serde_json::from_value(json!({
            "lane": "build", "claimable": ["first", "target"], "capacity_left": 2,
            "starts_pending": 1, "starts_unclaimed": 0
        }))
        .unwrap();
        targets.refresh(events, received, |_| None);
        let demand = DemandTime {
            requested: UNIX_EPOCH,
            received,
        };
        let found = History::read(&events.entries).candidates(
            &lane,
            (&events.entries, demand),
            1,
            targets,
            |_| true,
            |_| false,
        );
        let cards = found.cards.into_iter().take(found.room);
        cards.map(str::to_owned).collect()
    }

    #[test]
    fn only_the_current_working_generation_is_stopped_by_a_forced_cancel() {
        let mut events = Vec::new();
        for (launch, card, generation) in [("old", "a", 1), ("current", "a", 2), ("other", "b", 1)]
        {
            events.push(json!({
                "seq": events.len() + 1, "at": 100, "actor": "worker", "verb": "claim",
                "event": {"verb": "claim", "lane": "build", "launch": launch},
                "receipt": {"kind": "claimed", "card": card, "generation": generation}
            }));
        }
        for (card, form) in [
            ("A", json!({"kind": "cancel", "dependents": "keep"})),
            ("b", json!({"kind": "ship"})),
        ] {
            events.push(json!({
                "seq": events.len() + 1, "at": 101, "actor": "owner", "verb": "force",
                "event": {"verb": "force", "card": card, "form": form, "reason": "done"}
            }));
        }
        let events: Vec<types::Logged> = serde_json::from_value(json!(events)).unwrap();
        let history = History::read(&events);
        assert_eq!(history.cancelled().collect::<Vec<_>>(), ["current"]);
    }

    #[test]
    fn a_forced_resume_or_continue_leaves_a_working_generation_working() {
        let mut events = vec![json!({
            "seq": 1, "at": 100, "actor": "worker", "verb": "claim",
            "event": {"verb": "claim", "lane": "build", "launch": "current"},
            "receipt": {"kind": "claimed", "card": "a", "generation": 1}
        })];
        for form in [
            json!({"kind": "resume"}),
            json!({"kind": "continue", "adopts": []}),
        ] {
            events.push(json!({
                "seq": events.len() + 1, "at": 101, "actor": "owner", "verb": "force",
                "event": {"verb": "force", "card": "a", "form": form, "reason": "held"}
            }));
        }
        let events: Vec<types::Logged> = serde_json::from_value(json!(events)).unwrap();
        let history = History::read(&events);
        assert_eq!(history.cancelled().count(), 0);
        assert!(matches!(
            history.outcomes.get(&("a".to_owned(), 1)),
            Some(Outcome::Working)
        ));
    }

    #[test]
    fn only_a_newly_seen_claim_can_clear_the_pending_slot_after_release() {
        let mut events = start_events();
        let start = events.entries.pop().unwrap();
        let mut targets = Targets::default();
        targets.refresh(&events, 98, |_| None);
        targets.remember(&"local".parse().unwrap(), "build", "target", 98);
        // A lost reply alone cannot identify the pending slot.
        assert_eq!(select(&mut targets, &events, 99), ["target"]);
        events.entries.push(start);
        assert_eq!(select(&mut targets, &events, 100), ["first"]);
        events.entries.extend(
            serde_json::from_value::<Vec<types::Logged>>(json!([
                {"seq": 2, "at": 101, "actor": "worker", "verb": "claim",
                 "event": {"verb": "claim", "lane": "build", "launch": "local"},
                 "receipt": {"kind": "claimed", "card": "target", "generation": 1}},
                {"seq": 3, "at": 102, "actor": "worker", "verb": "release",
                 "event": {"verb": "release", "card": "target", "generation": 1, "reason": "empty"},
                 "receipt": {"kind": "released", "card": "target"}}
            ]))
            .unwrap(),
        );
        assert_eq!(select(&mut targets, &events, 102), ["first", "target"]);
        assert_eq!(select(&mut targets, &events, 103), ["target"]);
    }

    #[test]
    fn remembered_targets_expire_by_start_time_and_do_not_cross_a_restore() {
        let mut events = start_events();
        let mut targets = Targets::default();
        targets.refresh(&events, 98, |_| None);
        let launch = "local".parse().unwrap();
        targets.remember(&launch, "BUILD", "Target", 98);
        assert_eq!(select(&mut targets, &events, 699), ["first"]);
        assert_eq!(select(&mut targets, &events, 700), ["target"]);
        targets.remember(&launch, "build", "target", 701);
        targets.confirm(&launch);
        events.lineage = "restored".to_owned();
        events.entries.clear();
        assert_eq!(select(&mut targets, &events, 702), ["target"]);
    }
}
