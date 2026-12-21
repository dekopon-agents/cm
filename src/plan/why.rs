//! Follow live waits down to the next move. Closed gates leave the waits, so recover
//! them from the writes that opened them, starting at this submission only.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::Path;

use serde::Serialize;

use super::view;
use crate::adjudicate::{card_id, hold_text, lane_queue};
use crate::api::types::{
    CardView, EventView, FormView, GateRow, HoldView, LaneQueue, LaneRow, Receipt, RoleView,
    StateView, StateWord, VerdictWord, WhyWord,
};
use crate::id::{Id, same};
use crate::lanes::Lanes;
use crate::{Ctx, Error};

#[derive(Serialize)]
struct Report {
    steps: Vec<Step>,
    local_plan: Option<Plan>,
    runner: Option<Poll>,
    next: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Poll {
    Recent { seconds_ago: u64 },
    Stale { seconds_ago: u64 },
    Never,
}

impl Poll {
    async fn read(epoch: &Id) -> Result<Option<Self>, Error> {
        // Health reports one poll age for the API. Only the open epoch can use it.
        let health = super::read_health().await?;
        if !health.open.iter().any(|e| same(e, epoch.as_str())) {
            return Ok(None);
        }
        Ok(Some(match health.runner_polled_ago {
            Some(seconds_ago) if seconds_ago >= crate::run::CLAIM => Self::Stale { seconds_ago },
            Some(seconds_ago) => Self::Recent { seconds_ago },
            None => Self::Never,
        }))
    }

    fn action(&self, epoch: &Id) -> Option<String> {
        let reason = match self {
            Self::Recent { .. } => return None,
            Self::Stale { seconds_ago } => format!("runner poll stale ({}m ago)", seconds_ago / 60),
            Self::Never => "no runner poll since API startup".to_owned(),
        };
        Some(format!(
            "{reason}. Check {epoch} runner. Restart if stopped."
        ))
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
    for_card: Option<String>,
    waits_on: Vec<String>,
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
        stage: u64,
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
                            && crate::line::judged(write)
                                .is_some_and(|(gate, _, _)| same(gate, &name))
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
            let (gate, verdict, _) = crate::line::judged(write)?;
            verdict.filter(|_| same(gate, &card.line.card))
        }),
        _ => None,
    }
}

fn plan(table: &Result<Lanes, Error>, card: &CardView, children: &[CardView]) -> Plan {
    if same(&card.line.lane, crate::worktree::MERGE) {
        return Plan::Unknown("merge uses the original build lane's reviews and ship gate".into());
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

pub async fn why(ctx: &Ctx, card: &Id, lanes: Option<&Path>) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let table = ctx.lane_table(lanes).map(|(_, table)| table);
    let mut reads = Reads {
        epoch,
        seen: BTreeSet::from([card.as_str().to_ascii_lowercase()]),
        queues: BTreeMap::new(),
    };
    let mut steps = Vec::new();
    let mut local_plan = None;
    let mut pending = vec![(0, None, view(epoch, card).await?)];
    while let Some((depth, for_card, card)) = pending.pop() {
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
                stage: u64::from(g.stage) + 1,
                verdict: verdict(&card),
            },
        };
        if let Some(place) = &queue {
            let children = reads.children(&card, place).await?;
            if for_card.is_none() && matches!(role, Role::Work) {
                local_plan = Some(plan(&table, &card, &children));
            }
            pending.extend(
                children
                    .into_iter()
                    .rev()
                    .map(|c| (depth + 1, Some(card.line.card.clone()), c)),
            );
        }
        let waits_on = card.line.waits_on.into_iter().map(|w| w.card).collect();
        steps.push(Step {
            waits_on,
            depth,
            for_card,
            card: card.line.card,
            lane: card.line.lane,
            state: card.line.state,
            role,
            queue,
        });
    }
    let table = table
        .as_ref()
        .ok()
        .filter(|_| !matches!(local_plan, Some(Plan::Unknown(_))));
    let runner = if steps.iter().any(|step| step.needs_runner(table)) {
        Poll::read(epoch).await?
    } else {
        None
    };
    let next = runner
        .as_ref()
        .and_then(|poll| poll.action(epoch))
        // A worker may already hold one dependency while another can move now.
        .or_else(|| {
            steps
                .iter()
                .find_map(|step| step.command(table, lanes))
                .map(|args| format!("cm {args} --epoch {epoch}"))
        })
        .or_else(|| steps.iter().find_map(Step::wait))
        .or_else(|| {
            // A wait can have ended since the subject was read.
            steps.first()?.queue.as_ref()?;
            Some(format!("cm packet --card {card} --epoch {epoch}"))
        });
    let report = Report {
        steps,
        local_plan,
        runner,
        next,
    };
    ctx.show(&report, || report.plain())
}

impl Step {
    fn needs_runner(&self, table: Option<&Lanes>) -> bool {
        matches!(self.queue, Some(Place::Claimable { .. }))
            && !crate::line::person(&self.lane)
            && !matches!(
                table.and_then(|t| t.row(&self.lane)),
                Some(LaneRow::PersonLane(_))
            )
    }

    fn command(&self, table: Option<&Lanes>, lanes: Option<&Path>) -> Option<String> {
        let (lane, card) = (&self.lane, &self.card);
        match self.queue.as_ref()? {
            Place::Held(HoldView::PausedHold(h)) => {
                Some(format!("moves --card {}", h.bugs.first()?))
            }
            Place::Unknown => Some(format!("queue --lane {lane}")),
            Place::Claimable { count, .. } if self.needs_runner(table) => {
                if *count > 0 && matches!(self.role, Role::Work) && self.state == StateWord::Planned
                {
                    return Some(format!("card first --card {card} --dry-run"));
                }
                if *count == 0
                    && !same(lane, crate::worktree::MERGE)
                    && matches!(table?.row(lane), Some(LaneRow::ModelLane(_)))
                {
                    let mut args = format!("work --lane {lane} --card {card}");
                    if let Some(path) = lanes {
                        args.push_str(&format!(" --lanes {}", super::shell_word(path.to_str()?)));
                    }
                    return Some(args);
                }
                None
            }
            _ => None,
        }
    }

    fn wait(&self) -> Option<String> {
        use HoldView as H;
        let (lane, card) = (&self.lane, &self.card);
        Some(match self.queue.as_ref()? {
            Place::Held(H::WaitsHold(_) | H::SubmittedHold(_) | H::PreflightHold(_)) => {
                return None;
            }
            Place::Held(H::CappedHold(_) | H::PausedHold(_)) => {
                format!("wait for the owner on {card}")
            }
            Place::Held(H::FullHold(_)) => format!("wait for a {lane} worker to free a slot"),
            _ if crate::line::person(lane) => format!("wait for {lane} on {card}"),
            _ => format!("wait for the {lane} worker on {card}"),
        })
    }

    fn plain(&self) -> String {
        let indent = "  ".repeat(self.depth);
        let card = self
            .for_card
            .as_ref()
            .and_then(|parent| self.card.strip_prefix(parent))
            .filter(|suffix| suffix.starts_with('~'))
            .unwrap_or(&self.card);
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
        match &self.role {
            Role::Work => {}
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
            Some(Place::Held(h)) => row.push_str(&format!(", held: {}", hold_text(h))),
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
            Some(Place::Unknown) => row.push_str(", queue position unknown"),
            None => {}
        }
        if !self.waits_on.is_empty() {
            row.push_str(&format!(", waits on {}", self.waits_on.join(" ")));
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
        if let Some(next) = &self.next {
            rows.push(format!("next: {next}"));
        }
        rows.join("\n")
    }
}
