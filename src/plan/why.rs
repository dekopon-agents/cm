//! Follow live waits down to the next move. Closed gates leave the waits, so recover
//! them from the writes that opened them, starting at this submission only.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use serde::Serialize;

use super::{call, view, with};
use crate::adjudicate::{card_id, dates, held_text, lane_queue, unmet_dates};
use crate::api;
use crate::api::types::{
    BandWord, CardLine, CardView, EventView, FactKind, FormView, GateRow, HoldView, LaneQueue,
    LaneReport, Outside, PromiseWord, Receipt, ReleaseFact, RoleView, SkippedReviewView, StateView,
    StateWord, VerdictWord, WhyWord,
};
use crate::id::{Id, same};
use crate::lanes::{DISPUTES, Lanes, work_agent};
use crate::run::motorcade::{Ancestry, Lookup, Motorcade, Start};
use crate::{Ctx, Error};

#[derive(Serialize)]
struct Report {
    steps: Vec<Step>,
    #[serde(skip_serializing_if = "Option::is_none")]
    local_motorcade: Option<Motorcade>,
    local_plan: Option<Plan>,
    demand: Option<DemandRead>,
    next: Option<String>,
}

// Any demand read updates this age, including a manual one.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum DemandRead {
    SecondsAgo(u64),
    Never,
    Unavailable,
}

impl DemandRead {
    async fn read() -> Self {
        // Health is optional. Give the single GET a short deadline.
        match tokio::time::timeout(std::time::Duration::from_secs(2), super::read_health()).await {
            Ok(Ok(health)) => health
                .runner_polled_ago
                .map_or(Self::Never, Self::SecondsAgo),
            _ => Self::Unavailable,
        }
    }

    fn plain(&self) -> String {
        match self {
            Self::SecondsAgo(s) if *s < 60 => format!("demand last read {s}s ago"),
            Self::SecondsAgo(s) => format!("demand last read {}m ago", s / 60),
            Self::Never => "no demand read since API startup".into(),
            Self::Unavailable => "last demand read unavailable".into(),
        }
    }
}

#[derive(Serialize)]
struct Step {
    #[serde(skip)]
    depth: usize,
    card: String,
    lane: String,
    state: StateWord,
    #[serde(skip_serializing_if = "Option::is_none")]
    promise: Option<PromiseWord>,
    #[serde(skip_serializing_if = "Option::is_none")]
    for_card: Option<String>,
    waits_on: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    outside: Vec<Outside>,
    #[serde(skip_serializing_if = "Option::is_none")]
    date_advice: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    loop_report: Option<LaneReport>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    release_waits: Vec<ReleaseWait>,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine_wait: Option<String>,
    #[serde(flatten)]
    role: Role,
    queue: Option<Place>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Role {
    Work {
        #[serde(skip_serializing_if = "Vec::is_empty")]
        skipped_reviews: Vec<SkippedReviewView>,
    },
    Bug {
        why: WhyWord,
    },
    Preflight {
        verdict: Option<VerdictWord>,
    },
    Gate {
        name: String,
        submission: u32,
        stage: u64,
        verdict: Option<VerdictWord>,
    },
}

fn builder_claims(outside: &[Outside]) -> BTreeSet<String> {
    outside
        .iter()
        .filter(|w| !w.met && (w.after.is_some() || w.live.is_some() || w.released.is_some()))
        .filter_map(|w| w.claim.clone())
        .collect()
}

impl Role {
    fn advice<'a>(
        &self,
        line: &CardLine,
        work_claims: &BTreeSet<String>,
        waits: impl Iterator<Item = &'a Outside> + Clone,
        intro: &str,
        what: &str,
    ) -> String {
        let work = match self {
            Self::Work { .. } => Some(line.card.as_str()),
            Self::Preflight { .. } | Self::Gate { .. } => line.subject.as_deref(),
            Self::Bug { .. } => None,
        };
        let target = work.unwrap_or("the work card");
        let mut advice = intro.to_owned();
        let mut actions = Vec::new();
        if waits.clone().any(|w| w.claim.is_none()) {
            actions.push(format!(
                "change {what} in the card file by re-pinning {target} with cm card repin"
            ));
        }
        let lift = |card: &str| format!("lift the builder's wait with cm unpark {card}");
        let claims: BTreeSet<_> = waits.filter_map(|w| w.claim.clone()).collect();
        if matches!(self, Self::Preflight { .. }) && !claims.is_empty() {
            // A re-pin can carry the work card's wait onto preflight. Only a
            // different claim identifies a wait the preflight owns.
            if work_claims.is_empty() {
                let inspect = work.map_or_else(
                    || "inspect the work card".into(),
                    |subject| format!("run cm card show --card {subject}"),
                );
                advice.push_str(&format!(
                    " To see which card owns the builder's wait, {inspect}."
                ));
            } else {
                if !claims.is_disjoint(work_claims) {
                    actions.push(lift(target));
                }
                if !claims.is_subset(work_claims) {
                    actions.push(lift(&line.card));
                }
            }
        } else if !claims.is_empty() {
            actions.push(lift(&line.card));
        }
        if !actions.is_empty() {
            advice.push_str(&format!(
                " An operator with read and plan access can {}.",
                actions.join(" and ")
            ));
        }
        advice
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Place {
    Held(HoldView),
    Claimable { ahead: Vec<String>, count: usize },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Plan {
    LaterStages(Vec<Vec<GateRow>>),
    Unknown(String),
}

/// The API's effective answer and last observation stay in outside. Attach
/// the age and the operator's options to each question by its key.
#[derive(Serialize)]
struct ReleaseWait {
    key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    age_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    advice: Option<String>,
    #[serde(skip)]
    description: String,
}

fn releases(waits: &[Outside]) -> impl Iterator<Item = &Outside> {
    waits
        .iter()
        .filter(|w| w.live.is_some() || w.released.is_some())
}

fn agrees(a: &[Outside], b: &[Outside]) -> bool {
    fn target(w: &Outside) -> impl PartialEq + '_ {
        (&w.live, &w.released, &w.version, w.met)
    }
    fn question(f: &ReleaseFact) -> impl PartialEq + '_ {
        (
            &f.key, f.kind, &f.row, &f.repo, &f.version, &f.card, &f.commit, f.answer,
        )
    }
    dates(a).eq(dates(b))
        && releases(a).map(target).eq(releases(b).map(target))
        && releases(a).zip(releases(b)).all(|(x, y)| {
            x.facts.is_empty()
                || y.facts.is_empty()
                || x.facts
                    .iter()
                    .map(question)
                    .eq(y.facts.iter().map(question))
        })
}

fn release_waits(
    line: &CardLine,
    role: &Role,
    held: bool,
    work_claims: &BTreeSet<String>,
) -> Vec<ReleaseWait> {
    let now = crate::tokens::now();
    let mut waits = Vec::new();
    for wait in releases(&line.outside) {
        for fact in &wait.facts {
            let name = match fact.kind {
                FactKind::Live => wait.live.as_ref(),
                FactKind::Released => wait.released.as_ref(),
                FactKind::Pull => continue,
            };
            let name = fact.row.as_ref().or(name).unwrap_or(&fact.repo);
            let mut description = format!("{} {name}", fact.kind);
            if let Some(version) = fact.version.as_ref().or(wait.version.as_ref()) {
                description.push_str(&format!(" {version}"));
            }
            if let Some(card) = &fact.card {
                description.push_str(&format!(" for {card}"));
            }
            if let Some(commit) = &fact.commit {
                description.push_str(&format!(" at {commit}"));
            }
            let status = if wait.met { "met" } else { "unmet" };
            description.push_str(&format!(
                " ({}): {status}, answer {}",
                fact.repo, fact.answer
            ));
            if let Some(reason) = &fact.reason {
                description.push_str(&format!(" ({reason})"));
            }
            let age_seconds = fact.last.as_ref().map(|last| {
                let age = now.saturating_sub(last.start);
                description.push_str(&format!(
                    ", last read {} at {} ({age}s ago, pass {})",
                    last.answer,
                    crate::run::stamp(last.start),
                    last.pass
                ));
                if let Some(seen) = &last.seen {
                    description.push_str(&format!(", saw {seen}"));
                }
                if let Some(reason) = &last.reason
                    && Some(reason) != fact.reason.as_ref()
                {
                    description.push_str(&format!(", {reason}"));
                }
                age
            });
            if age_seconds.is_none() {
                description.push_str(", no reading yet");
            }
            let advice = (held && !wait.met).then(|| {
                role.advice(
                    line,
                    work_claims,
                    std::iter::once(wait),
                    "The loop checks again next pass.",
                    "the wait",
                )
            });
            waits.push(ReleaseWait {
                key: fact.key.clone(),
                age_seconds,
                advice,
                description,
            });
        }
    }
    waits
}

struct Reads<'a> {
    epoch: &'a Id,
    seen: BTreeSet<String>,
    queues: BTreeMap<String, LaneQueue>,
}

impl Reads<'_> {
    // A direct preflight query has no work step. Read its subject for evidence
    // without adding it to the wait chain or following its dependencies.
    async fn work_claims(&self, subject: &str, steps: &[Step]) -> BTreeSet<String> {
        if self.seen.contains(&subject.to_ascii_lowercase()) {
            return steps
                .iter()
                .find(|s| matches!(s.role, Role::Work { .. }) && same(&s.card, subject))
                .map_or_else(BTreeSet::new, |s| builder_claims(&s.outside));
        }
        let read = async { view(self.epoch, &card_id(subject)?).await };
        match read.await {
            Ok(card)
                if matches!(card.detail.role, RoleView::WorkView(_))
                    && same(&card.line.card, subject) =>
            {
                builder_claims(&card.line.outside)
            }
            Ok(_) => BTreeSet::new(),
            Err(error) => {
                tracing::debug!(%error, "checking builder waits on {subject}");
                BTreeSet::new()
            }
        }
    }

    async fn place(&mut self, card: &mut CardView) -> Result<Option<Place>, Error> {
        let line = &mut card.line;
        let queue = match self.queues.entry(line.lane.to_ascii_lowercase()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(lane_queue(self.epoch, &line.lane).await?),
        };
        let mut ahead = Vec::new();
        for row in &queue.cards {
            if same(&row.card, &line.card) {
                // A repin or a reading can change the hold between requests.
                if !row.outside.is_empty() {
                    if !line.outside.is_empty() && !agrees(&line.outside, &row.outside) {
                        return Ok(None);
                    }
                    if line.outside.is_empty() || row.outside.iter().any(|w| !w.facts.is_empty()) {
                        line.outside.clone_from(&row.outside);
                    }
                }
                return Ok(if row.claimable {
                    Some(Place::Claimable {
                        count: ahead.len(),
                        ahead,
                    })
                } else {
                    row.hold.clone().map(Place::Held)
                });
            }
            if row.claimable {
                ahead.push(row.card.clone());
            }
        }
        // The card may have left its lane between the two reads.
        Ok(None)
    }

    fn swaps<'a>(&'a self, report: &'a Report) -> Vec<(&'a Step, &'a str)> {
        let mut swaps = Vec::new();
        for step in &report.steps {
            if report.start(step).is_some()
                || !matches!(step.role, Role::Work { .. })
                || step.state != StateWord::Planned
                || !matches!(step.queue, Some(Place::Claimable { count: 1.., .. }))
            {
                continue;
            }
            let queue = &self.queues[&step.lane.to_ascii_lowercase()];
            for row in queue
                .cards
                .iter()
                .take_while(|r| !same(&r.card, &step.card))
            {
                if row.claimable && row.seat.band == BandWord::Work {
                    swaps.push((step, row.card.as_str()));
                }
            }
        }
        swaps
    }

    async fn children(&mut self, card: &CardView, place: &Place) -> Result<Vec<CardView>, Error> {
        let mut names: VecDeque<_> = card.line.waits_on.iter().map(|w| w.card.clone()).collect();
        if let Place::Held(HoldView::PausedHold(pause)) = place {
            names.extend(pause.bugs.iter().cloned());
        }
        if let RoleView::WorkView(work) = &card.detail.role {
            names.extend(work.preflight.clone());
        }
        let submitted = matches!(card.detail.standing, StateView::OpenView(_));
        // A continue resubmits the same revision. Follow only the last opening,
        // even when an earlier submit also names this card.
        if submitted
            && let Some(write) = card
                .history
                .iter()
                .filter(|write| match (&write.receipt, &write.event) {
                    (Some(Receipt::Submitted(s)), _) => {
                        same(&s.card, &card.line.card) && s.submission == card.detail.submissions
                    }
                    (Some(Receipt::Forced(f)), Some(EventView::ForceView(force))) => {
                        same(&f.card, &card.line.card)
                            && matches!(force.form, FormView::ContinueForm(_))
                    }
                    _ => false,
                })
                .max_by_key(|write| write.seq)
        {
            names.extend(write.opened.iter().cloned());
        }

        let mut children = Vec::new();
        while let Some(name) = names.pop_front() {
            if !self.seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let child = view(self.epoch, &card_id(&name)?).await?;
            match &child.detail.role {
                RoleView::AfterView(gate) if submitted => {
                    if gate.submission != card.detail.submissions
                        || !child
                            .line
                            .subject
                            .as_ref()
                            .is_some_and(|s| same(s, &card.line.card))
                    {
                        continue;
                    }
                    for write in &child.history {
                        if !write.opened.is_empty()
                            && crate::line::judged(write).is_some_and(|(gate, _)| same(gate, &name))
                        {
                            names.extend(write.opened.iter().cloned());
                        }
                    }
                }
                RoleView::PreflightView(_) => {}
                _ if child.line.state == StateWord::Shipped
                    && !card.line.waits_on.iter().any(|w| same(&name, &w.card)) =>
                {
                    continue;
                }
                _ => {}
            }
            children.push(child);
        }
        children.sort_by_key(|c| match &c.detail.role {
            RoleView::WorkView(_) => (0, 0, false),
            RoleView::PreflightView(_) => (1, 0, false),
            RoleView::BugView(_) => (2, 0, false),
            RoleView::AfterView(g) => (3, g.stage, verdict(c) != Some(VerdictWord::Accept)),
        });
        Ok(children)
    }
}

fn verdict(card: &CardView) -> Option<VerdictWord> {
    match &card.detail.standing {
        StateView::JudgedView(j) => Some(j.verdict),
        StateView::ForcedView(_) => card.history.iter().rev().find_map(|write| {
            let (gate, verdict) = crate::line::judged(write)?;
            verdict.filter(|_| same(gate, &card.line.card))
        }),
        _ => None,
    }
}

fn plan(
    table: &Result<Lanes, Error>,
    card: &CardView,
    children: &[CardView],
    skipped_reviews: &[SkippedReviewView],
) -> Plan {
    if same(&card.line.lane, crate::worktree::MERGE) {
        return Plan::Unknown("a merge's later gates aren't worked out here".into());
    }
    let table = match table {
        Ok(table) => table,
        Err(e) => return Plan::Unknown(e.to_string()),
    };
    let Some(row) = table.row(&card.line.lane) else {
        return Plan::Unknown(format!("no lane {} in the table", card.line.lane));
    };
    let head = row.head();
    if let (RoleView::WorkView(work), Some(lane)) = (&card.detail.role, &head.preflight)
        && work.preflight.is_none()
        && !card.history.iter().any(|w| {
            matches!(&w.event, Some(EventView::CreateView(c))
            if c.checked.is_some() && same(&c.lane, &head.name)
            && c.file.reference == work.file.reference && c.file.hash == work.file.hash)
        })
    {
        return Plan::Unknown(format!(
            "lane requires preflight on {lane}, but no preflight or covering check is recorded"
        ));
    }
    for child in children {
        if let RoleView::PreflightView(_) = child.detail.role {
            let agrees = match &head.preflight {
                Some(lane) => same(lane, &child.line.lane),
                // A move can cancel the old preflight but leave it in the work view.
                None => child.line.state == StateWord::Cancelled,
            };
            if !agrees {
                return Plan::Unknown(format!("preflight conflicts with {}", child.line.lane));
            }
        }
    }
    let opened = match &card.detail.standing {
        StateView::OpenView(open) => open.stage as usize + 1,
        _ => 0,
    };
    // Compare the entire observed prefix, ignoring the order within parallel stages.
    let key = |stage: usize, name: &str, lane: &str| {
        (stage, name.to_ascii_lowercase(), lane.to_ascii_lowercase())
    };
    let mut actual = children
        .iter()
        .filter_map(|child| match &child.detail.role {
            RoleView::AfterView(g) => Some(key(g.stage as usize, &g.gate, &child.line.lane)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut expected = Vec::new();
    for i in 0..opened {
        let Some(stage) = head.after.get(i).filter(|stage| !stage.is_empty()) else {
            return Plan::Unknown(format!("no stage {} in the table", i + 1));
        };
        expected.extend(stage.iter().map(|g| key(i, &g.name, &g.lane)));
    }
    // A kept review names only the gate. It can account for one slot in a
    // completed stage, never a gate in the open stage.
    let mut kept: BTreeSet<_> = skipped_reviews
        .iter()
        .map(|r| r.gate.to_ascii_lowercase())
        .collect();
    expected.retain(|(stage, name, _)| stage + 1 == opened || !kept.remove(name));
    actual.sort();
    expected.sort();
    if actual != expected || (opened > 0 && !kept.is_empty()) {
        return Plan::Unknown("gate stages conflict with the card or are incomplete".into());
    }
    Plan::LaterStages(head.after[opened..].to_vec())
}

pub async fn why(ctx: &Ctx, card: &Id, lanes: Option<&Path>) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let table = ctx.lane_table(lanes).map(|(_, table)| table);
    for _ in 0..2 {
        if let Some(report) = snapshot(epoch, card, &table).await? {
            // A gate read or an ancestry lookup can straddle two motorcades.
            match (&report.local_motorcade, Motorcade::read(epoch)) {
                (None, None) => {}
                (Some(before), Some(now)) if before.same_holder(&now) => {}
                _ => continue,
            }
            return ctx.show(&report, || report.plain());
        }
    }
    ctx.show(&serde_json::json!({"changing":card,"next":null}), || {
        format!("{card} is changing. No next action.")
    })
}

async fn snapshot(
    epoch: &Id,
    card: &Id,
    table: &Result<Lanes, Error>,
) -> Result<Option<Report>, Error> {
    let mut reads = Reads {
        epoch,
        seen: BTreeSet::from([card.as_str().to_ascii_lowercase()]),
        queues: BTreeMap::new(),
    };
    let mut steps = Vec::new();
    let mut local_plan = None;
    let first = view(epoch, card).await?;
    let lineage = first.lineage.clone();
    let mut local_motorcade = Motorcade::read(epoch);
    let mut ancestry = Ancestry::default();
    let mut pending = vec![(0, None, first)];
    while let Some((depth, for_card, mut card)) = pending.pop() {
        if local_motorcade.is_some() {
            if card.lineage != lineage {
                return Ok(None);
            }
            ancestry.record(&card.line);
        }
        let machine_wait = crate::run::machine_wait(&card).map(|w| w.to_string());
        let role = match &card.detail.role {
            RoleView::WorkView(work) => Role::Work {
                skipped_reviews: work
                    .skipped_reviews
                    .iter()
                    .filter(|r| r.submission == card.detail.submissions)
                    .cloned()
                    .collect(),
            },
            RoleView::BugView(b) => Role::Bug { why: b.why },
            RoleView::PreflightView(_) => Role::Preflight {
                verdict: verdict(&card),
            },
            RoleView::AfterView(g) => Role::Gate {
                name: g.gate.clone(),
                submission: g.submission,
                stage: u64::from(g.stage) + 1,
                verdict: verdict(&card),
            },
        };
        // A closed gate's line can still list its subject's waits.
        let mut queue = None;
        let mut loop_report = None;
        let mut waits_on = Vec::new();
        let mut date_advice = None;
        let mut work_claims = BTreeSet::new();
        if !matches!(card.line.state, StateWord::Shipped | StateWord::Cancelled) {
            let Some(place) = reads.place(&mut card).await?.filter(|p| p.agrees(&card)) else {
                return Ok(None);
            };
            let children = reads.children(&card, &place).await?;
            if let StateView::OpenView(open) = &card.detail.standing
                && !children.iter().any(|child| {
                    matches!(&child.detail.role, RoleView::AfterView(g) if g.stage == open.stage)
                        && matches!(child.line.state, StateWord::Planned | StateWord::Working)
                })
            {
                // A withdrawal or stage change can close the gates after the parent read.
                return Ok(None);
            }
            if for_card.is_none()
                && let Role::Work { skipped_reviews } = &role
            {
                local_plan = Some(plan(table, &card, &children, skipped_reviews));
            }
            pending.extend(
                children
                    .into_iter()
                    .rev()
                    .map(|c| (depth + 1, Some(card.line.card.clone()), c)),
            );
            if matches!(place, Place::Held(_)) {
                if matches!(role, Role::Preflight { .. })
                    && let Some(subject) = &card.line.subject
                    && !builder_claims(&card.line.outside).is_empty()
                {
                    work_claims = reads.work_claims(subject, &steps).await;
                }
                let dates = card
                    .line
                    .outside
                    .iter()
                    .filter(|w| !w.met && w.after.is_some());
                if dates.clone().next().is_some() {
                    date_advice = Some(role.advice(
                        &card.line,
                        &work_claims,
                        dates,
                        "The API checks dates at claim time.",
                        "dates",
                    ));
                }
            }
            loop_report = reads
                .queues
                .get(&card.line.lane.to_ascii_lowercase())
                .and_then(|q| q.loop_report.clone());
            queue = Some(place);
            waits_on = card.line.waits_on.drain(..).map(|w| w.card).collect();
        }
        steps.push(Step {
            loop_report,
            release_waits: release_waits(
                &card.line,
                &role,
                matches!(queue, Some(Place::Held(_))),
                &work_claims,
            ),
            machine_wait,
            waits_on,
            outside: card.line.outside,
            date_advice,
            depth,
            for_card,
            card: card.line.card,
            lane: card.line.lane,
            state: card.line.state,
            promise: match &card.detail.role {
                RoleView::WorkView(work) => work.promise.or(card.line.promise),
                _ => card.line.promise,
            },
            role,
            queue,
        });
    }
    // A wait may have ended between the two card reads, even on a shared branch.
    if steps.iter().any(|s| {
        matches!(s.state, StateWord::Shipped | StateWord::Cancelled)
            && steps
                .iter()
                .any(|p| p.waits_on.iter().any(|name| same(name, &s.card)))
    }) {
        return Ok(None);
    }
    let mut lookup = Lookup::Why {
        epoch,
        lineage: &lineage,
        remaining: 8,
    };
    if let Some(hold) = &mut local_motorcade {
        let starts = steps
            .iter()
            .filter(|s| s.new_start())
            .map(|s| (s.card.as_str(), s.lane.as_str()));
        hold.classify(&mut ancestry, starts, &mut lookup).await;
    }
    let report = Report {
        steps,
        local_motorcade,
        local_plan,
        demand: None,
        next: None,
    };
    next(reads, report, ancestry, lookup).await
}

async fn next(
    reads: Reads<'_>,
    mut report: Report,
    mut ancestry: Ancestry,
    mut lookup: Lookup<'_>,
) -> Result<Option<Report>, Error> {
    let epoch = reads.epoch;
    if let Some(decision) = report.steps.iter().find_map(Step::decision) {
        report.next = Some(format!("cm moves --card {decision} --epoch {epoch}"));
        return Ok(Some(report));
    }
    // Even claimable work can still be working under a lapsed lease. Check
    // planned state once, only if the queue contains a possible swap.
    let swaps = reads.swaps(&report);
    if !swaps.is_empty() {
        let board = call!(with(epoch, "read")?, get_board, epoch.as_str(), None)?;
        let roots = report
            .local_motorcade
            .as_ref()
            .and_then(Motorcade::epoch_roots);
        if roots.is_some() {
            for line in &board.cards {
                ancestry.record(line);
            }
        }
        let planned = |lane: &str, name: &str| {
            board.cards.iter().any(|c| {
                c.state == StateWord::Planned
                    && c.waits_on.is_empty()
                    && same(&c.lane, lane)
                    && same(&c.card, name)
            })
        };
        for (step, other) in swaps {
            if !planned(&step.lane, &step.card)
                || board
                    .lanes
                    .iter()
                    .any(|l| l.paused && same(&l.lane, &step.lane))
            {
                return Ok(None);
            }
            if planned(&step.lane, other) {
                if let Some(roots) = &roots
                    && ancestry.epoch_start(roots, other, &mut lookup).await != Start::Family
                {
                    continue;
                }
                report.next = Some(format!(
                    "cm card first --card {} --dry-run --epoch {epoch}",
                    step.card
                ));
                return Ok(Some(report));
            }
        }
    }
    if let Some(step) = report
        .steps
        .iter()
        .find(|s| matches!(s.queue, Some(Place::Claimable { .. })))
        .or_else(|| report.steps.iter().find(|s| s.waiting_here()))
    {
        let (card, lane) = (&step.card, &step.lane);
        report.next = Some(match (&step.queue, report.start(step)) {
            (Some(Place::Held(HoldView::LastAttemptHold(_))), _) => {
                format!("the next claim files a cap bug and skips {card}")
            }
            (Some(Place::Held(HoldView::CappedHold(hold))), _) => {
                if hold.counter == api::types::CounterWord::Rounds {
                    format!("wait for {DISPUTES} on {card}")
                } else {
                    format!("wait for a decision on {card}")
                }
            }
            (_, Some(Start::Held)) => {
                format!("wait for the local motorcade to end before {card} can start on {lane}")
            }
            (_, Some(Start::Unknown)) => {
                format!("check the local motorcade before expecting a start for {card} on {lane}")
            }
            _ if crate::line::person(lane) => format!("wait for {lane} on {card}"),
            (other, _) => {
                report.demand = Some(DemandRead::read().await);
                let who = match step.role {
                    Role::Gate { .. } if same(lane, crate::run::SHIP) => "script",
                    Role::Preflight { .. } | Role::Gate { .. } => "reader",
                    Role::Work { .. } | Role::Bug { .. } => work_agent(lane),
                };
                if matches!(other, Some(Place::Held(HoldView::FullHold(_)))) {
                    format!("wait for a {who} to free a slot on {lane}")
                } else {
                    format!("wait for the {who} on {card} ({lane})")
                }
            }
        });
    } else {
        report.next = report.steps.iter().rev().find_map(Step::date_wait);
    }
    Ok(Some(report))
}

impl Place {
    // A claimable row rules out unmet waits even when it omits the list.
    fn agrees(&self, card: &CardView) -> bool {
        let standing = &card.detail.standing;
        let leased = matches!(standing, StateView::ClaimView(c)
            if !c.cut && c.lease_until.is_none_or(|end| end > crate::tokens::now()));
        let submitted = matches!(standing, StateView::OpenView(_));
        let waits = &card.line.waits_on;
        leased == matches!(self, Self::Held(HoldView::LeasedHold(_)))
            && submitted == matches!(self, Self::Held(HoldView::SubmittedHold(_)))
            && match self {
                Self::Claimable { .. } => {
                    waits.is_empty() && card.line.outside.iter().all(|wait| wait.met)
                }
                Self::Held(HoldView::WaitsHold(h)) => h
                    .cards
                    .iter()
                    .all(|name| waits.iter().any(|w| same(name, &w.card))),
                _ => true,
            }
    }
}

fn short_name<'a>(name: &'a str, parent: Option<&str>) -> &'a str {
    parent
        .and_then(|p| name.strip_prefix(p))
        .filter(|suffix| suffix.starts_with('~'))
        .unwrap_or(name)
}

impl Step {
    fn new_start(&self) -> bool {
        // A lapsed claim still says working, even when only capacity holds its next start.
        !crate::line::person(&self.lane)
            && (self.state == StateWord::Planned
                || matches!(
                    self.queue,
                    Some(Place::Claimable { .. } | Place::Held(HoldView::FullHold(_)))
                ))
    }

    fn date_wait(&self) -> Option<String> {
        if !matches!(self.queue, Some(Place::Held(HoldView::OutsideHold(_)))) {
            return None;
        }
        // UTC timestamps sort in time order without the Z, even with fractional seconds.
        let last = unmet_dates(&self.outside).max_by_key(|after| after.trim_end_matches('Z'))?;
        Some(format!("wait until {last} for {}", self.card))
    }

    fn decision(&self) -> Option<&str> {
        match self.queue.as_ref()? {
            Place::Claimable { .. }
                if same(&self.lane, DISPUTES)
                    && matches!(self.role, Role::Bug { why } if why != WhyWord::Hand) =>
            {
                Some(&self.card)
            }
            _ => None,
        }
    }

    fn waiting_here(&self) -> bool {
        matches!(
            self.queue,
            Some(Place::Held(
                HoldView::LastAttemptHold(_)
                    | HoldView::CappedHold(_)
                    | HoldView::FullHold(_)
                    | HoldView::LeasedHold(_)
            ))
        )
    }

    fn plain(&self, start: Option<Start>) -> String {
        let indent = "  ".repeat(self.depth);
        let card = short_name(&self.card, self.for_card.as_deref());
        let status = |verdict| match verdict {
            Some(VerdictWord::Accept) => "accepted",
            Some(VerdictWord::Fix) => "refused (fix)",
            Some(VerdictWord::Conflict) => "conflict",
            None if self.queue.is_some() => "open",
            None => "closed",
        };
        let lane = &self.lane;
        let state = self.state;
        let mut row = format!("{indent}{card} on {lane}: {state}");
        if let Some(word) = self.promise {
            row.push_str(&format!(", kind={word}"));
        }
        match &self.role {
            Role::Work { .. } => {}
            Role::Bug { why } => row.push_str(&format!(", bug ({why})")),
            Role::Preflight { verdict } => {
                row.push_str(&format!(", preflight {}", status(*verdict)))
            }
            Role::Gate {
                name,
                submission,
                stage,
                verdict,
            } => {
                row.push_str(&format!(", submission {submission} stage {stage}"));
                if !same(name, lane) {
                    row.push_str(&format!(" {name}"));
                }
                row.push_str(&format!(" {}", status(*verdict)));
            }
        }
        match &self.queue {
            Some(Place::Held(HoldView::SubmittedHold(_) | HoldView::WaitsHold(_))) => {}
            Some(Place::Held(HoldView::LastAttemptHold(_))) => {
                row.push_str(", claim lapsed on last attempt")
            }
            Some(Place::Held(h)) => row.push_str(&format!(", {}", held_text(h, &self.outside))),
            Some(Place::Claimable { count: 0, .. }) => row.push_str(", claimable"),
            Some(Place::Claimable { ahead, count }) => {
                const PREVIEW: usize = 3;
                row.push_str(&format!(", {count} claimable ahead"));
                for name in ahead.iter().take(PREVIEW) {
                    row.push_str(&format!("\n{indent}  - {name}"));
                }
                if *count > PREVIEW {
                    row.push_str(&format!("\n{indent}  ... and {} more", count - PREVIEW));
                }
            }
            None => {}
        }
        if let Some(wait) = &self.machine_wait {
            row.push_str(&format!(", {wait}"));
        }
        if !self.waits_on.is_empty() {
            row.push_str(", waits on");
            for name in &self.waits_on {
                row.push(' ');
                row.push_str(short_name(name, Some(&self.card)));
            }
        }
        row.push_str(&crate::adjudicate::parking(&self.outside));
        if let Role::Work { skipped_reviews } = &self.role {
            for review in skipped_reviews {
                row.push_str(&format!(
                    "\n{indent}  {} approval kept from submission {} for submission {}",
                    review.gate, review.accepted, review.submission
                ));
            }
        }
        if let Some(start) = start {
            row.push_str(&format!("\n{indent}  {}", start.plain()));
        }
        if let Some(report) = &self.loop_report {
            let state = if report.closed { "closed" } else { "open" };
            row.push_str(&format!(
                "\n{indent}  loop reported {lane} {state} at pass time {}",
                crate::run::stamp(report.at)
            ));
        }
        for (after, met) in dates(&self.outside) {
            let status = if met { "met" } else { "unmet" };
            row.push_str(&format!("\n{indent}  after {after}: {status}"));
        }
        if let Some(advice) = &self.date_advice {
            row.push_str(&format!("\n{indent}  {advice}"));
        }
        for wait in &self.release_waits {
            row.push_str(&format!("\n{indent}  {}", wait.description));
            if let Some(advice) = &wait.advice {
                row.push_str(&format!("\n{indent}  {advice}"));
            }
        }
        row
    }
}

impl Report {
    fn start(&self, step: &Step) -> Option<Start> {
        self.local_motorcade.as_ref()?.start(&step.card)
    }

    fn plain(&self) -> String {
        let mut rows = self
            .steps
            .iter()
            .map(|s| s.plain(self.start(s)))
            .collect::<Vec<_>>();
        if let Some(hold) = &self.local_motorcade {
            rows.push(hold.plain());
        }
        match &self.local_plan {
            Some(Plan::Unknown(reason)) => {
                rows.push(format!("local plan: later stages unknown ({reason})"))
            }
            Some(Plan::LaterStages(stages)) if stages.is_empty() => {
                rows.push("local plan: no later stages".into())
            }
            Some(Plan::LaterStages(stages)) => {
                let stages = stages
                    .iter()
                    .map(|stage| {
                        stage
                            .iter()
                            .map(|g| {
                                if same(&g.name, &g.lane) {
                                    g.name.clone()
                                } else {
                                    format!("{} on {}", g.name, g.lane)
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" + ")
                    })
                    .collect::<Vec<_>>();
                rows.push(format!("local plan: {}", stages.join(" -> ")));
            }
            None => {}
        }
        if let Some(demand) = &self.demand {
            rows.push(format!(
                "{}. The operator knows whether the loop is stopped.",
                demand.plain()
            ));
        }
        if let Some(next) = &self.next {
            rows.push(format!("next: {next}"));
        }
        rows.join("\n")
    }
}
