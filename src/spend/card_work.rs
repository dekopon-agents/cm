//! Compare the runs for a work card with what shipped.

mod history;

use std::collections::BTreeMap;
use std::fmt::Display;
use std::path::Path;

use serde::{Deserialize, Serialize};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use self::history::{History, Kind};
use super::{Reader, Run, Sources, runs};
use crate::api::{
    self,
    types::{CardLine, Logged, StateWord, VerbWord},
};
use crate::id::same;
use crate::plan::{self, call, with};
use crate::spawn::Class;
use crate::{Ctx, Error, Id, strict, worktree};

#[derive(Default, Serialize)]
struct Totals<N = u64> {
    runs: N,
    minutes: f64,
    output_tokens: N,
    cost_usd: Option<f64>,
    unknown: N,
}

impl Totals {
    fn add(&mut self, record: &Run) {
        self.runs += 1;
        self.output_tokens += record.output_tokens.unwrap_or_default();
        match record.cost_usd {
            Some(price) => *self.cost_usd.get_or_insert(0.) += price,
            None => self.unknown += 1,
        }
    }
}

impl<N: Display + PartialEq + From<u8>> Totals<N> {
    fn plain(&self) -> String {
        let cost = self
            .cost_usd
            .map_or("unknown".into(), |n| format!("${n:.2}"));
        let unit = if self.runs == N::from(1) {
            "run"
        } else {
            "runs"
        };
        format!(
            "{} {unit}  {:.2} min  {} tokens  {cost}  {} unpriced",
            self.runs, self.minutes, self.output_tokens, self.unknown
        )
    }
}

#[derive(Default, Serialize)]
struct Numbers<N = u64> {
    #[serde(flatten)]
    total: Totals<N>,
    elapsed_minutes: Option<f64>,
    lines_changed: Option<N>,
    review_returns: N,
}

impl<N: Display + PartialEq + From<u8>> Numbers<N> {
    fn plain(&self) -> String {
        let elapsed = self
            .elapsed_minutes
            .map_or("-".into(), |n| format!("{n:.2}"));
        let lines = self
            .lines_changed
            .as_ref()
            .map_or("-".into(), ToString::to_string);
        format!(
            "{}  {elapsed} elapsed min  {lines} lines  review returns {}",
            self.total.plain(),
            self.review_returns
        )
    }
}

#[derive(Serialize)]
struct Card {
    card: String,
    #[serde(flatten)]
    numbers: Numbers,
    shipped: bool,
    predecessor: Option<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    by_kind: BTreeMap<Kind, Totals>,
    #[serde(skip)]
    first: Option<u64>,
}

impl Card {
    fn plain(&self) -> String {
        let status = if self.shipped { "shipped" } else { "unshipped" };
        let mut line = format!("{}  {}  {status}", self.card, self.numbers.plain());
        if let Some(previous) = &self.predecessor {
            line.push_str(&format!("  PR from {previous}"));
        }
        for (kind, total) in &self.by_kind {
            line.push_str(&format!("\n  {}  {}", kind.name(), total.plain()));
        }
        line
    }

    fn pull(&mut self, url: &str) -> Result<(), Error> {
        #[derive(Deserialize, Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Pull {
            additions: u64,
            deletions: u64,
            merged_at: Option<String>,
        }
        let text = worktree::gh(
            Path::new("."),
            Class::Local,
            &["pr", "view", url, "--json", "additions,deletions,mergedAt"],
        )?;
        let invalid = |why| Error::Tool {
            command: format!("gh pr view {url}"),
            why,
        };
        let pull: Pull = strict::subset(text.as_bytes()).map_err(|e| invalid(e.to_string()))?;
        self.numbers.lines_changed = Some(
            pull.additions
                .checked_add(pull.deletions)
                .ok_or_else(|| invalid("line count overflow".into()))?,
        );
        if let (Some(first), Some(merged)) = (self.first, pull.merged_at) {
            let end = OffsetDateTime::parse(&merged, &Rfc3339)
                .map_err(|e| invalid(format!("mergedAt: {e}")))?
                .unix_timestamp();
            let end = u64::try_from(end).map_err(|e| invalid(format!("mergedAt: {e}")))?;
            self.numbers.elapsed_minutes = end.checked_sub(first).map(minutes);
        }
        Ok(())
    }
}

fn minutes(seconds: u64) -> f64 {
    seconds as f64 / 60.
}

#[derive(Serialize)]
struct Report {
    cards: Vec<Card>,
    median: Option<Numbers<f64>>,
}

impl Report {
    fn new(mut cards: Vec<Card>) -> Self {
        cards.sort_by(|a, b| {
            b.numbers
                .total
                .cost_usd
                .partial_cmp(&a.numbers.total.cost_usd)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let median = (!cards.is_empty()).then(|| {
            let middle = |column: fn(&Numbers) -> Option<f64>| {
                let mut values: Vec<_> = cards.iter().filter_map(|c| column(&c.numbers)).collect();
                values.sort_by(f64::total_cmp);
                let last = values.len().checked_sub(1)?;
                Some(f64::midpoint(values[last / 2], values[values.len() / 2]))
            };
            Numbers {
                total: Totals {
                    runs: middle(|n| Some(n.total.runs as f64)).unwrap_or_default(),
                    minutes: middle(|n| Some(n.total.minutes)).unwrap_or_default(),
                    output_tokens: middle(|n| Some(n.total.output_tokens as f64))
                        .unwrap_or_default(),
                    cost_usd: middle(|n| n.total.cost_usd),
                    unknown: middle(|n| Some(n.total.unknown as f64)).unwrap_or_default(),
                },
                elapsed_minutes: middle(|n| n.elapsed_minutes),
                lines_changed: middle(|n| n.lines_changed.map(|v| v as f64)),
                review_returns: middle(|n| Some(n.review_returns as f64)).unwrap_or_default(),
            }
        });
        Self { cards, median }
    }

    fn plain(&self) -> String {
        let Some(median) = &self.median else {
            return "No shipped cards.".into();
        };
        let mut lines: Vec<_> = self.cards.iter().map(Card::plain).collect();
        lines.push(format!("Median  {}", median.plain()));
        lines.join("\n")
    }
}

async fn select(
    epoch: &Id,
    requested: Option<&Id>,
    mut board: Vec<CardLine>,
    history: &History,
    lineage: &str,
) -> Result<BTreeMap<String, Card>, Error> {
    // The board lists live cards. A submission or a forced ship can also
    // belong to a cancelled card, so check the actual standing off board.
    let mut candidates = BTreeMap::new();
    if let Some(id) = requested {
        candidates.insert(id.as_str().to_ascii_lowercase(), id.as_str());
    } else {
        for (key, submission) in &history.submissions {
            candidates.insert(key.clone(), submission.card.as_str());
        }
    }
    for line in &board {
        candidates.remove(&line.card.to_ascii_lowercase());
    }
    for name in candidates.into_values() {
        let view = plan::view(epoch, &name.parse().map_err(Error::Input)?).await?;
        if view.lineage != lineage {
            return Err(Error::Input(
                "the epoch was restored during the read, run again".into(),
            ));
        }
        board.push(view.line);
    }
    let mut cards = BTreeMap::new();
    for line in board {
        let shipped = line.state == StateWord::Shipped;
        if line.subject.is_some()
            || line.subject_lane.is_some()
            || !requested.map_or(shipped, |id| same(id.as_str(), &line.card))
        {
            continue;
        }
        cards.insert(
            line.card.to_ascii_lowercase(),
            Card {
                card: line.card,
                shipped,
                predecessor: None,
                first: None,
                numbers: Numbers::default(),
                by_kind: BTreeMap::new(),
            },
        );
    }
    Ok(cards)
}

/// What `cm card work` charges a card: its runs and their list-price dollars, `None` when
/// no run of it was priced.
pub(crate) struct Charged {
    pub runs: u64,
    pub cost_usd: Option<f64>,
}

/// What `cm card work` charges each of `cards` in `epoch`, from the same run records,
/// each run attributed as it attributes them, read with the read token of `token`. Keyed
/// by the card's lowercase id.
pub(crate) async fn charged(
    token: &Id,
    epoch: &Id,
    board: &[CardLine],
    events: &[Logged],
    cards: &[&str],
) -> Result<BTreeMap<String, Charged>, Error> {
    let history = History::read(board, events);
    let mut totals: BTreeMap<String, Totals> = cards
        .iter()
        .map(|card| (card.to_ascii_lowercase(), Totals::default()))
        .collect();
    runs(
        &super::path()?,
        Some(&Reader::new(token, vec![epoch.clone()])?),
        false,
        |run, _| {
            if !same(&run.epoch, epoch.as_str()) {
                return;
            }
            let card = run.card.to_ascii_lowercase();
            let (root, _) = history.attribute(&card, &run.stage);
            if let Some(total) = totals.get_mut(root) {
                total.add(&run);
            }
        },
    )
    .await?;
    Ok(totals
        .into_iter()
        .map(|(card, total)| {
            let charged = Charged {
                runs: total.runs,
                cost_usd: total.cost_usd,
            };
            (card, charged)
        })
        .collect())
}

pub(crate) async fn show(ctx: &Ctx, requested: Option<&Id>) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let events = call!(
        with(epoch, "read")?,
        list_events,
        epoch.as_str(),
        None,
        None
    )?;
    if events.entries.iter().any(|e| e.verb == VerbWord::Prune) {
        return Err(Error::Input(
            "the epoch's event history has been pruned".into(),
        ));
    }
    let board = call!(with(epoch, "read")?, get_board, epoch.as_str(), None)?;
    let mut history = History::read(&board.cards, &events.entries);
    let mut cards = select(epoch, requested, board.cards, &history, &events.lineage).await?;
    for gate in &history.fixes {
        let (root, kind) = history.attribute(gate, "");
        if kind == Kind::Review
            && let Some(row) = cards.get_mut(root)
        {
            row.numbers.review_returns += 1;
        }
    }

    // Charge each run separately. Only the last finish is needed to time a
    // claim without a closing event, even if its harness ran several times.
    let mut sources = Sources::default();
    runs(
        &super::path()?,
        Some(&Reader::new(epoch, vec![epoch.clone()])?),
        false,
        |run, source| {
            if !same(&run.epoch, epoch.as_str()) {
                return;
            }
            let card = run.card.to_ascii_lowercase();
            let (root, kind) = history.attribute(&card, &run.stage);
            let Some(row) = cards.get_mut(root) else {
                return;
            };
            sources.add(source);
            row.numbers.total.add(&run);
            if requested.is_some() {
                row.by_kind.entry(kind).or_default().add(&run);
            }
            let Some(launch) = run.launch else { return };
            let key = (card, launch.to_ascii_lowercase());
            if let Some(claim) = history.claims.get_mut(&key) {
                let (_, end) = claim.last_run.get_or_insert((kind, run.ended));
                *end = (*end).max(run.ended);
            }
        },
    )
    .await?;
    for ((card, _), claim) in &history.claims {
        let (root, _) = history.attribute(card, "");
        let Some(row) = cards.get_mut(root) else {
            continue;
        };
        row.first = Some(
            row.first
                .map_or(claim.start, |first| first.min(claim.start)),
        );
        if let Some((kind, end)) = claim.last_run {
            let worked = minutes(claim.end.unwrap_or(end).saturating_sub(claim.start));
            row.numbers.total.minutes += worked;
            if let Some(total) = row.by_kind.get_mut(&kind) {
                total.minutes += worked;
            }
        }
    }
    for (name, row) in &mut cards {
        if let Some(submission) = history.submissions.get(name) {
            row.predecessor.clone_from(&submission.predecessor);
            if let Some(url) = &submission.pull {
                row.pull(url)?;
            }
        }
    }
    #[derive(Serialize)]
    struct WithSources<'a, T> {
        #[serde(flatten)]
        report: T,
        sources: &'a Sources,
    }
    if let Some(id) = requested {
        let row = cards
            .into_values()
            .next()
            .ok_or_else(|| Error::Input(format!("{id} is not a work card")))?;
        ctx.show(
            &WithSources {
                report: &row,
                sources: &sources,
            },
            || format!("{}\n{sources}", row.plain()),
        )
    } else {
        let report = Report::new(cards.into_values().collect());
        ctx.show(
            &WithSources {
                report: &report,
                sources: &sources,
            },
            || format!("{}\n{sources}", report.plain()),
        )
    }
}
