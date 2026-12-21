//! Follow live waits down to the next move. Closed gates leave the waits, so recover
//! them from the writes that opened them, starting at this submission only.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::Serialize;

use super::view;
use crate::adjudicate::{card_id, hold_text, lane_queue};
use crate::api::types::{
    CardView, GateRow, HoldView, LaneQueue, LaneRow, Receipt, RoleView, StateView, StateWord,
    VerdictWord, WhyWord,
};
use crate::id::{Id, same};
use crate::lanes::Lanes;
use crate::{Ctx, Error, run};

#[derive(Serialize)]
struct Report {
    steps: Vec<Step>,
    local_plan: Option<Plan>,
    next: Option<String>,
}

#[derive(Serialize)]
struct Step {
    card: String,
    lane: String,
    state: StateWord,
    #[serde(skip_serializing_if = "Option::is_none")]
    for_card: Option<String>,
    #[serde(flatten)]
    role: Role,
    queue: Option<Place>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Role {
    Work,
    Bug {
        why: WhyWord,
    },
    Preflight {
        verdict: Option<VerdictWord>,
    },
    Gate {
        name: String,
        submission: u32,
        stage: u32,
        verdict: Option<VerdictWord>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Place {
    Held(HoldView),
    Claimable { ahead: Vec<String>, count: usize },
    Unknown,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Plan {
    LaterStages(Vec<Vec<GateRow>>),
    Unknown(String),
}

struct Reads<'a> {
    epoch: &'a Id,
    seen: BTreeSet<String>,
    queues: BTreeMap<String, LaneQueue>,
}

impl Reads<'_> {
    async fn place(&mut self, card: &CardView) -> Result<Option<Place>, Error> {
        let line = &card.line;
        if matches!(line.state, StateWord::Shipped | StateWord::Cancelled) {
            return Ok(None);
        }
        let queue = match self.queues.entry(line.lane.to_ascii_lowercase()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(lane_queue(self.epoch, &line.lane).await?),
        };
        let mut ahead = Vec::new();
        for row in &queue.cards {
            if same(&row.card, &line.card) {
                return Ok(Some(if row.claimable {
                    Place::Claimable {
                        count: ahead.len(),
                        ahead,
                    }
                } else {
                    row.hold.clone().map_or(Place::Unknown, Place::Held)
                }));
            }
            if row.claimable {
                ahead.push(row.card.clone());
            }
        }
        // The card may have left its lane between the two reads.
        Ok(Some(Place::Unknown))
    }

    async fn children(&mut self, card: &CardView, place: &Place) -> Result<Vec<CardView>, Error> {
        let mut names: VecDeque<_> = card.line.waits_on.iter().map(|w| w.card.clone()).collect();
        if let Place::Held(HoldView::WaitsHold(h)) = place {
            names.extend(h.cards.iter().cloned());
        }
        if let RoleView::WorkView(work) = &card.detail.role {
            names.extend(work.preflight.clone());
        }
        let submitted = matches!(card.detail.standing, StateView::OpenView(_));
        if submitted {
            for write in &card.history {
                if let Some(Receipt::Submitted(s)) = &write.receipt
                    && same(&s.card, &card.line.card)
                    && s.submission == card.detail.submissions
                {
                    names.extend(write.opened.iter().cloned());
                }
            }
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
                    // Only this gate's own verdict can open the following stage.
                    for write in &child.history {
                        if let Some(Receipt::Judged(j)) = &write.receipt
                            && same(&j.card, &name)
                        {
                            names.extend(write.opened.iter().cloned());
                        }
                    }
                }
                RoleView::PreflightView(_) => {}
                _ if child.line.state == StateWord::Shipped => continue,
                _ => {}
            }
            children.push(child);
        }
        children.sort_by_key(|c| match &c.detail.role {
            RoleView::WorkView(_) | RoleView::BugView(_) => (0, 0, false),
            RoleView::PreflightView(_) => (1, 0, false),
            RoleView::AfterView(g) => (2, g.stage, verdict(c) != Some(VerdictWord::Accept)),
        });
        Ok(children)
    }
}

fn verdict(card: &CardView) -> Option<VerdictWord> {
    match &card.detail.standing {
        StateView::JudgedView(j) => Some(j.verdict),
        _ => None,
    }
}

fn plan(table: &Result<Lanes, Error>, card: &CardView, children: &[CardView]) -> Plan {
    let table = match table {
        Ok(table) => table,
        Err(e) => return Plan::Unknown(e.to_string()),
    };
    let Some(row) = table.row(&card.line.lane) else {
        return Plan::Unknown(format!("no lane {} in the table", card.line.lane));
    };
    let head = row.head();
    for child in children {
        if let RoleView::PreflightView(_) = child.detail.role
            && !head
                .preflight
                .as_ref()
                .is_some_and(|lane| same(lane, &child.line.lane))
        {
            return Plan::Unknown(format!("preflight conflicts with {}", child.line.lane));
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
    actual.sort();
    expected.sort();
    if actual != expected {
        return Plan::Unknown("gate stages conflict with the card or are incomplete".into());
    }
    Plan::LaterStages(head.after[opened..].to_vec())
}

pub async fn why(ctx: &Ctx, card: &Id) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let table = ctx
        .config()
        .and_then(|config| config.lanes())
        .and_then(|p| run::read_lanes(&p));
    let mut reads = Reads {
        epoch,
        seen: BTreeSet::from([card.as_str().to_ascii_lowercase()]),
        queues: BTreeMap::new(),
    };
    let mut report = Report {
        steps: Vec::new(),
        local_plan: None,
        next: None,
    };
    let mut pending = vec![(None, view(epoch, card).await?)];
    while let Some((for_card, card)) = pending.pop() {
        let queue = reads.place(&card).await?;
        let role = match &card.detail.role {
            RoleView::WorkView(_) => Role::Work,
            RoleView::BugView(b) => Role::Bug { why: b.why },
            RoleView::PreflightView(_) => Role::Preflight {
                verdict: verdict(&card),
            },
            RoleView::AfterView(g) => Role::Gate {
                name: g.gate.clone(),
                submission: g.submission,
                stage: g.stage + 1,
                verdict: verdict(&card),
            },
        };
        if let Some(place) = &queue {
            let children = reads.children(&card, place).await?;
            if for_card.is_none() && matches!(role, Role::Work) {
                report.local_plan = Some(plan(&table, &card, &children));
            }
            pending.extend(
                children
                    .into_iter()
                    .rev()
                    .map(|c| (Some(card.line.card.clone()), c)),
            );
        }
        let step = Step {
            for_card,
            card: card.line.card,
            lane: card.line.lane,
            state: card.line.state,
            role,
            queue,
        };
        report.steps.push(step);
    }
    let table = table
        .as_ref()
        .ok()
        .filter(|_| !matches!(report.local_plan, Some(Plan::Unknown(_))));
    report.next = report.steps.iter().find_map(|step| step.next(epoch, table));
    if report.next.is_none()
        && let Some(step) = report.steps.iter().rev().find(|s| s.queue.is_some())
    {
        report.next = Some(format!("wait for the owner on {}", step.card));
    }
    ctx.show(&report, || report.plain())
}

impl Step {
    fn next(&self, epoch: &Id, table: Option<&Lanes>) -> Option<String> {
        let (lane, card) = (&self.lane, &self.card);
        let command = |args: String| format!("cm {args} --epoch {epoch}");
        let worker = || format!("wait for the {lane} worker on {card}");
        Some(match self.queue.as_ref()? {
            Place::Held(HoldView::PausedHold(h)) => {
                command(format!("moves --card {}", h.bugs.first()?))
            }
            Place::Held(HoldView::FullHold(_)) => {
                format!("wait for a {lane} worker to free a slot")
            }
            Place::Held(HoldView::LeasedHold(_) | HoldView::LastAttemptHold(_)) => worker(),
            Place::Held(_) => return None,
            Place::Unknown => command(format!("queue --lane {lane}")),
            Place::Claimable { .. } if crate::line::person(lane) => {
                format!("wait for {lane} on {card}")
            }
            Place::Claimable { count, .. }
                if *count > 0
                    && matches!(self.role, Role::Work)
                    && self.state == StateWord::Planned =>
            {
                command(format!("card first --card {card} --dry-run"))
            }
            Place::Claimable { count: 0, .. }
                if matches!(table.and_then(|t| t.row(lane)), Some(LaneRow::ModelLane(_)))
                    && !same(lane, "merge") =>
            {
                command(format!("work --lane {lane} --card {card}"))
            }
            Place::Claimable { .. } => worker(),
        })
    }

    fn plain(&self) -> String {
        let prefix = self
            .for_card
            .as_ref()
            .map_or(String::new(), |c| format!("  for {c}: "));
        let status = |verdict| match verdict {
            Some(VerdictWord::Accept) => "accepted",
            Some(VerdictWord::Fix) => "refused (fix)",
            Some(VerdictWord::Conflict) => "conflict",
            None if self.queue.is_some() => "open",
            None => "closed",
        };
        let role = match &self.role {
            Role::Work => String::new(),
            Role::Bug { why } => format!("bug ({why}) "),
            Role::Preflight { verdict } => format!("preflight {} ", status(*verdict)),
            Role::Gate {
                name,
                submission,
                stage,
                verdict,
            } => format!(
                "submission {submission} stage {stage} {name} {} ",
                status(*verdict)
            ),
        };
        let mut row = format!(
            "{prefix}{role}{} on {}: {}",
            self.card, self.lane, self.state
        );
        match &self.queue {
            Some(Place::Held(HoldView::SubmittedHold(_))) => {}
            Some(Place::Held(h)) => row.push_str(&format!(", held: {}", hold_text(h))),
            Some(Place::Claimable { ahead, count }) => {
                row.push_str(&format!(", {count} claimable ahead"));
                if !ahead.is_empty() {
                    row.push_str(&format!(": {}", ahead.join(" ")));
                }
            }
            Some(Place::Unknown) => row.push_str(", queue position unknown"),
            None => {}
        }
        row
    }
}

impl Report {
    fn plain(&self) -> String {
        let mut rows = self.steps.iter().map(Step::plain).collect::<Vec<_>>();
        match &self.local_plan {
            Some(Plan::Unknown(reason)) => {
                rows.push(format!("local plan: later stages unknown ({reason})"))
            }
            Some(Plan::LaterStages(stages)) if stages.is_empty() => {
                rows.push("local plan: no later stages".into())
            }
            Some(Plan::LaterStages(stages)) => {
                for stage in stages {
                    let gates = stage
                        .iter()
                        .map(|g| format!("{} on {}", g.name, g.lane))
                        .collect::<Vec<_>>();
                    rows.push(format!("local plan: then {}", gates.join(", ")));
                }
            }
            None => {}
        }
        if let Some(next) = &self.next {
            rows.push(format!("next: {next}"));
        }
        rows.join("\n")
    }
}
