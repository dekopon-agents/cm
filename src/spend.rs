//! One observation per harness execution. The local outbox precedes every send.

mod outbox;
pub(crate) use outbox::{Counter, Signer, current, push, retry};

pub(crate) mod capture;

mod card_work;
pub(crate) use card_work::{pull_size, show as card_work};

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::api::{
    self,
    types::{Pin, Run, RunId, Usage},
};
use crate::worktree::ClaimFile;
use crate::{Ctx, Error, Id, setup, tokens};
use outbox::{Reader, Sources, runs};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Price {
    input: f64,
    cached_input: f64,
    cache_write: f64,
    output: f64,
}

impl Price {
    pub(crate) fn problems(&self, model: &str) -> Vec<String> {
        [
            ("input", self.input),
            ("cached_input", self.cached_input),
            ("cache_write", self.cache_write),
            ("output", self.output),
        ]
        .into_iter()
        .filter(|(_, rate)| !rate.is_finite() || *rate < 0.)
        .map(|(field, _)| format!("prices.{model}.{field} must be finite and non-negative"))
        .collect()
    }

    fn cost(self, usage: &Counts) -> Option<f64> {
        let fresh = usage
            .input_tokens
            .checked_sub(usage.cached_input_tokens)?
            .checked_sub(usage.cache_write_input_tokens)?;
        let cost = (fresh as f64 * self.input
            + usage.cached_input_tokens as f64 * self.cached_input
            + usage.cache_write_input_tokens as f64 * self.cache_write
            + usage.output_tokens as f64 * self.output)
            / 1_000_000.;
        cost.is_finite().then_some(cost)
    }
}

/// Resolved with the command so changes to settings cannot reprice a running worker.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Kit {
    pub(crate) harness: String,
    pub(crate) model: String,
    pub(crate) effort: String,
    pub(crate) price: Option<Price>,
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Counts {
    pub(crate) input_tokens: u64,
    pub(crate) cached_input_tokens: u64,
    #[serde(default)]
    pub(crate) cache_write_input_tokens: u64,
    pub(crate) output_tokens: u64,
}

impl Counts {
    pub(crate) fn add(&mut self, more: &Self) {
        for (sum, more) in [
            (&mut self.input_tokens, more.input_tokens),
            (&mut self.cached_input_tokens, more.cached_input_tokens),
            (
                &mut self.cache_write_input_tokens,
                more.cache_write_input_tokens,
            ),
            (&mut self.output_tokens, more.output_tokens),
        ] {
            *sum = sum.saturating_add(more);
        }
    }
}

pub(crate) enum Meter {
    Codex(Counts),
    Claude(Counts, Option<f64>),
}

impl Meter {
    /// Preserve the API's inclusive input convention without losing cache writes locally.
    pub(crate) fn api(&self) -> Option<Usage> {
        let (counts, input_tokens) = match self {
            Self::Codex(c) => (c, c.input_tokens),
            Self::Claude(c, _) => (
                c,
                c.input_tokens
                    .checked_add(c.cache_write_input_tokens)?
                    .checked_add(c.cached_input_tokens)?,
            ),
        };
        Some(Usage {
            input_tokens,
            cached_input_tokens: counts.cached_input_tokens,
            output_tokens: counts.output_tokens,
        })
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Record {
    epoch: Id,
    /// An id, but for a review's on an older line. A line that did not parse would make the
    /// whole file unreadable, so `outbox` renames that one as it reads.
    card: String,
    lane: Id,
    /// Absent from a captured run alone, whose `lane` is the stage its caller named.
    launch: Option<Id>,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    /// Claude session or Codex thread. Absent from older lines.
    session_id: Option<String>,
    ended_at: u64,
    usage: Option<Counts>,
    pub(crate) cost_usd: Option<f64>,
    #[serde(default)]
    record: serde_json::Value,
    /// Absent on lines written before cm kept it. Its keys are read by whoever reads the runs.
    shape: Option<serde_json::Map<String, serde_json::Value>>,
    /// Absent on lines written before cm sent runs.
    delivery: Option<Delivery>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Delivery {
    id: RunId,
    client_version: String,
    /// Absent on a standalone review, which has no claim.
    generation: Option<u64>,
    /// Absent on a captured run, which has no packet.
    packet_hash: Option<String>,
    pins: Option<Vec<Pin>>,
    /// The reader knows the input convention even for a handwritten command.
    input_tokens: Option<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Reset {
    Time { since: u64 },
    // Honor a reset from an older binary through import.
    Offset(u64),
}

fn path() -> Result<PathBuf, Error> {
    Ok(setup::state_root()?.join("spend.jsonl"))
}

pub(crate) fn reset(ctx: &Ctx) -> Result<(), Error> {
    let input = io::stdin();
    if !input.is_terminal() {
        return Err(Error::SpendResetNeedsTerminal);
    }
    writeln!(
        io::stderr(),
        "Type reset and press Enter to clear the local spend counter across all epochs."
    )
    .map_err(|e| Error::io(Path::new("stderr"), e))?;
    let mut answer = String::new();
    input
        .read_line(&mut answer)
        .map_err(|e| Error::io(Path::new("stdin"), e))?;
    if answer != "reset\n" {
        return Err(Error::SpendResetCancelled);
    }

    let path = path()?;
    let reset = Reset::Time {
        since: tokens::now(),
    };
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    }
    setup::write(&path.with_extension("reset"), &reset)?;
    ctx.show(&serde_json::json!({"reset": true}), || {
        "Local spend reset.".into()
    })
}

/// Who ran: the claim's epoch, card, lane and launch, an adjudicator's or a standalone review's,
/// or what the caller of `cm capture` named.
pub(crate) struct Whose<'a> {
    pub(crate) epoch: &'a Id,
    pub(crate) card: Id,
    pub(crate) lane: &'a Id,
    pub(crate) launch: Option<&'a Id>,
    pub(crate) generation: Option<u64>,
    pub(crate) pins: Option<&'a [Pin]>,
    pub(crate) packet_hash: Option<&'a str>,
}

impl<'a> Whose<'a> {
    pub(crate) fn claimed(
        file: &'a ClaimFile,
        packet_hash: Option<&'a str>,
    ) -> Result<Self, Error> {
        Ok(Self {
            epoch: &file.epoch,
            card: file.card.parse().map_err(Error::Input)?,
            lane: &file.lane,
            launch: Some(&file.launch),
            generation: Some(file.generation),
            pins: Some(&file.pins),
            packet_hash,
        })
    }
}

/// The name a standalone review of `repo` at `head` is recorded under, in place of a card.
pub(crate) fn review(repo: &str, head: &str) -> Result<Id, String> {
    let head = head.get(..12).unwrap_or(head);
    format!("review.{}.{head}", repo.replace('/', ".")).parse()
}

/// Appends the run to the outbox, then sends it. A failed send leaves it there for a later
/// one and is no error here. Returns the line as appended.
pub(crate) async fn record(
    whose: Whose<'_>,
    kit: Option<Kit>,
    command: &[String],
    run: &mut crate::harness::Run,
    trace: &crate::telemetry::Span,
    signer: Option<Signer<'_>>,
) -> Result<Record, Error> {
    ended(whose, kit, command, run, trace)?
        .enqueue(signer)
        .await
}

/// The run's line, not yet appended.
fn ended(
    whose: Whose<'_>,
    kit: Option<Kit>,
    command: &[String],
    run: &mut crate::harness::Run,
    trace: &crate::telemetry::Span,
) -> Result<Record, Error> {
    let id = match &run.attempt_id {
        Some(id) => id.clone(),
        None => Id::random().map_err(|e| Error::Input(format!("no run randomness: {e}")))?,
    };
    let last = run.meter.take();
    let session_id = run.session_id.take();
    let inclusive = last.as_ref().and_then(Meter::api);
    let (usage, cost_usd) = match last {
        Some(Meter::Claude(counts, cost)) => (Some(counts), cost),
        Some(Meter::Codex(counts)) => {
            let cost = kit
                .as_ref()
                .filter(|kit| kit.harness == "codex-exec")
                .and_then(|kit| kit.price)
                .and_then(|price| price.cost(&counts));
            (Some(counts), cost)
        }
        None => (None, None),
    };
    if let (Some(total), Some(counts)) = (&inclusive, &usage) {
        trace.usage(total, counts.cache_write_input_tokens);
    }
    if let Some(cost) = cost_usd {
        trace.cost(cost);
    }
    if let Some(id) = &session_id {
        trace.text("cm.session_id", id);
    }
    let (harness, model, effort) = match kit {
        // A captured run's can be unknown, and is then empty.
        Some(kit) => {
            let known = |name: String| (!name.is_empty()).then_some(name);
            (Some(kit.harness), known(kit.model), known(kit.effort))
        }
        None => {
            let program = command
                .first()
                .and_then(|p| Path::new(p).file_name())
                .map(|p| p.to_string_lossy().into_owned());
            (program, None, None)
        }
    };
    Ok(Record {
        epoch: whose.epoch.clone(),
        card: whose.card.into(),
        lane: whose.lane.clone(),
        launch: whose.launch.cloned(),
        harness,
        model,
        effort,
        session_id,
        ended_at: tokens::now(),
        usage,
        cost_usd,
        record: run.record.take(),
        shape: Some(std::mem::take(&mut run.shape)),
        delivery: Some(Delivery {
            id: id
                .as_str()
                .try_into()
                .map_err(|e| Error::Input(format!("run id: {e}")))?,
            generation: whose.generation,
            pins: whose.pins.map(<[Pin]>::to_vec),
            packet_hash: whose.packet_hash.map(str::to_owned),
            client_version: api::VERSION.into(),
            input_tokens: inclusive.map(|u| u.input_tokens),
        }),
    })
}

#[derive(Default, Serialize)]
struct Total {
    runs: u64,
    unknown: u64,
    cost_usd: f64,
}

impl Total {
    fn add(&mut self, cost: Option<f64>) {
        self.runs += 1;
        match cost {
            Some(cost) => self.cost_usd += cost,
            None => self.unknown += 1,
        }
    }

    fn plain(&self, name: &str) -> String {
        let unit = if self.runs == 1 { "run" } else { "runs" };
        format!(
            "{name}  ${:.2}  {} {unit}  {} unknown",
            self.cost_usd, self.runs, self.unknown
        )
    }
}

#[derive(Serialize)]
struct Row {
    name: Option<String>,
    #[serde(flatten)]
    total: Total,
}

type Groups = BTreeMap<Option<String>, Total>;

fn ranked(groups: Groups) -> Vec<Row> {
    let mut rows: Vec<_> = groups
        .into_iter()
        .map(|(name, total)| Row { name, total })
        .collect();
    rows.sort_by(|a, b| b.total.cost_usd.total_cmp(&a.total.cost_usd));
    rows
}

#[derive(Serialize)]
struct Report {
    sources: Sources,
    since: Option<u64>,
    total: Total,
    by_model: Vec<Row>,
    by_lane: Vec<Row>,
    by_card: Vec<Row>,
}

impl Report {
    async fn read(path: &Path, reader: Option<&Reader>) -> Result<Self, Error> {
        let mut sources = Sources::default();
        let mut since = None;
        let mut total = Total::default();
        let (mut models, mut lanes, mut cards) = (Groups::new(), Groups::new(), Groups::new());
        runs(path, reader, true, |r, source| {
            sources.add(source);
            since = Some(r.ended.min(since.unwrap_or(r.ended)));
            let card = format!("{}/{}", r.epoch, r.card).to_ascii_lowercase();
            total.add(r.cost_usd);
            models
                .entry((!r.model.is_empty()).then_some(r.model))
                .or_default()
                .add(r.cost_usd);
            lanes
                .entry(Some(r.stage.to_ascii_lowercase()))
                .or_default()
                .add(r.cost_usd);
            cards.entry(Some(card)).or_default().add(r.cost_usd);
        })
        .await?;
        Ok(Self {
            sources,
            since,
            total,
            by_model: ranked(models),
            by_lane: ranked(lanes),
            by_card: ranked(cards),
        })
    }

    fn plain(&self) -> String {
        let mut lines = vec![self.total.plain("Total"), self.sources.to_string()];
        if let Some(since) = self.since {
            lines.push(format!("Since {since} (Unix seconds)"));
        }
        for (heading, rows) in [
            ("By model", &self.by_model),
            ("By lane", &self.by_lane),
            ("By card", &self.by_card),
        ] {
            lines.push(heading.to_owned());
            for row in rows {
                lines.push(row.total.plain(row.name.as_deref().unwrap_or("(unknown)")));
            }
        }
        lines.join("\n")
    }
}

pub(crate) async fn show(ctx: &Ctx) -> Result<(), Error> {
    let path = path()?;
    retry(None).await?;
    let report = Report::read(&path, Reader::all(|| ctx.epoch())?.as_ref()).await?;
    ctx.show(&report, || report.plain())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_cost_is_known_but_impossible_cache_counts_are_not() {
        let price = Price {
            input: 2.,
            cached_input: 0.,
            cache_write: 3.,
            output: 8.,
        };
        let mut counts = Counts {
            input_tokens: 100,
            cached_input_tokens: 100,
            cache_write_input_tokens: 0,
            output_tokens: 0,
        };
        assert_eq!(price.cost(&counts), Some(0.));
        counts.cache_write_input_tokens = 1;
        assert_eq!(price.cost(&counts), None);
        counts.cache_write_input_tokens = 0;
        counts.cached_input_tokens += 1;
        assert_eq!(price.cost(&counts), None);
    }

    #[test]
    fn codex_cache_writes_replace_the_input_rate() {
        let price = Price {
            input: 2.,
            cached_input: 0.5,
            cache_write: 3.,
            output: 8.,
        };
        let mut counts = Counts {
            input_tokens: 12_000_000,
            cached_input_tokens: 4_000_000,
            cache_write_input_tokens: 7_000_000,
            output_tokens: 0,
        };
        assert_eq!(price.cost(&counts), Some(25.));
        counts.input_tokens = 11_000_000;
        assert_eq!(price.cost(&counts), Some(23.));
        counts.cache_write_input_tokens = u64::MAX;
        assert_eq!(price.cost(&counts), None);
    }

    #[tokio::test]
    async fn groups_fold_id_case_and_keep_the_same_card_in_different_epochs_separate() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("spend.jsonl");
        for (epoch, lane, cost_usd) in [
            ("demo", "a", None),
            ("other", "A", Some(1.5)),
            ("DEMO", "b", Some(2.)),
        ] {
            Record {
                epoch: epoch.parse().unwrap(),
                card: "item".into(),
                lane: lane.parse().unwrap(),
                launch: Some("repeated".parse().unwrap()),
                harness: Some("tool".into()),
                model: None,
                effort: None,
                session_id: None,
                record: serde_json::Value::Null,
                shape: None,
                delivery: None,
                ended_at: 10,
                usage: None,
                cost_usd,
            }
            .append(&path)
            .unwrap();
        }
        let report = Report::read(&path, None).await.unwrap();
        assert!(
            report
                .plain()
                .contains("(unknown)  $3.50  3 runs  1 unknown")
        );
        assert_eq!(report.by_lane.len(), 2);
        assert_eq!(report.by_lane[1].name.as_deref(), Some("a"));
        assert_eq!(report.by_lane[1].total.runs, 2);
        assert_eq!(report.by_lane[1].total.unknown, 1);
        assert_eq!(report.by_card.len(), 2);
        assert_eq!(report.by_card[0].name.as_deref(), Some("demo/item"));
        assert_eq!(report.by_card[0].total.cost_usd, 2.);
        assert_eq!(report.by_card[0].total.unknown, 1);
    }

    #[tokio::test]
    async fn interrupted_reset_leaves_the_previous_boundary_in_force() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("spend.jsonl");
        let marker = path.with_extension("reset");
        let record = r#"{"epoch":"demo","card":"one","lane":"a","launch":"first","ended_at":42,"cost_usd":1.25}"#;
        let line = format!("{record}\n");
        fs::write(&path, line.repeat(2)).unwrap();
        setup::write(&marker, &line.len()).unwrap();
        // An interrupted write before the atomic rename cannot advance the counter.
        fs::write(
            path.with_extension("part-unfinished"),
            (2 * line.len()).to_string(),
        )
        .unwrap();
        let report = Report::read(&path, None).await.unwrap();
        // Both records ended in the inclusive reset second.
        assert_eq!(report.total.cost_usd, 2.5);
        assert_eq!(report.by_card[0].total.runs, 2);
        fs::write(&path, "").unwrap();
        assert!(matches!(
            Report::read(&path, None).await,
            Err(Error::SpendResetPastEnd { .. })
        ));
    }

    #[tokio::test]
    async fn simultaneous_finishes_of_the_same_launch_append_two_whole_records() {
        let state = tempfile::tempdir().unwrap();
        let path = state.path().join("spend.jsonl");
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for cost in [1.25, 2.5] {
                let barrier = &barrier;
                let path = &path;
                scope.spawn(move || {
                    let record = Record {
                        epoch: "demo".parse().unwrap(),
                        card: "one".into(),
                        lane: "test".parse().unwrap(),
                        launch: Some("same".parse().unwrap()),
                        harness: None,
                        model: None,
                        effort: None,
                        session_id: None,
                        record: serde_json::Value::Null,
                        shape: None,
                        delivery: None,
                        ended_at: 77,
                        usage: Some(Counts {
                            input_tokens: 1,
                            cached_input_tokens: 0,
                            cache_write_input_tokens: 0,
                            output_tokens: 1,
                        }),
                        cost_usd: Some(cost),
                    };
                    barrier.wait();
                    record.append(path).unwrap();
                });
            }
        });
        let report = Report::read(&path, None).await.unwrap();
        assert_eq!(report.since, Some(77));
        assert_eq!(report.total.runs, 2);
        assert_eq!(report.total.cost_usd, 3.75);
        assert_eq!(report.by_card.len(), 1);
        assert_eq!(report.by_card[0].total.runs, 2);
    }
}
