//! Machine-local list prices and one immutable observation per harness execution.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::api::types::Usage;
use crate::worktree::ClaimFile;
use crate::{Ctx, Error, Id, setup};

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

#[derive(Deserialize, Serialize)]
pub(crate) struct Run {
    // Shared by the worker and recorder. Retries can reuse both launch and timestamp.
    id: Id,
    epoch: Id,
    card: String,
    lane: Id,
    launch: Id,
    kit: Option<Kit>,
}

impl Run {
    pub(crate) fn new(file: &ClaimFile, kit: Option<Kit>) -> Result<Self, Error> {
        Ok(Self {
            id: Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?,
            epoch: file.epoch.clone(),
            card: file.card.clone(),
            lane: file.lane.clone(),
            launch: file.launch.clone(),
            kit,
        })
    }

    pub(crate) fn prepare() -> Result<PathBuf, Error> {
        let dir = directory()?;
        fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        Ok(dir)
    }

    pub(crate) fn finish(self, ended_at: u64, last: Option<Meter>) -> Result<(), Error> {
        let cost_usd = match &last {
            Some(Meter::Claude(_, cost)) => *cost,
            Some(Meter::Codex(counts)) => self
                .kit
                .as_ref()
                .filter(|kit| kit.harness == "codex-exec")
                .and_then(|kit| kit.price)
                .and_then(|price| price.cost(counts)),
            None => None,
        };
        let (harness, model, effort) = match self.kit {
            Some(kit) => (Some(kit.harness), Some(kit.model), Some(kit.effort)),
            None => (None, None, None),
        };
        let record = Record {
            epoch: self.epoch,
            card: self.card,
            lane: self.lane,
            launch: self.launch,
            harness,
            model,
            effort,
            ended_at,
            usage: last.map(|m| match m {
                Meter::Claude(counts, _) | Meter::Codex(counts) => counts,
            }),
            cost_usd,
        };
        // The operator may have rotated the directory since launch.
        record.save(&Self::prepare()?, &self.id)
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Counts {
    pub(crate) input_tokens: u64,
    pub(crate) cached_input_tokens: u64,
    #[serde(default)]
    pub(crate) cache_write_input_tokens: u64,
    pub(crate) output_tokens: u64,
}

#[derive(Clone, Deserialize, Serialize)]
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

#[derive(Deserialize, Serialize)]
struct Record {
    epoch: Id,
    card: String,
    lane: Id,
    launch: Id,
    harness: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    ended_at: u64,
    usage: Option<Counts>,
    cost_usd: Option<f64>,
}

fn directory() -> Result<PathBuf, Error> {
    Ok(setup::state_root()?.join("spend"))
}

impl Record {
    fn save(&self, dir: &Path, id: &Id) -> Result<(), Error> {
        let path = dir.join(format!("{id}.json"));
        // The worker checks only after reaping the recorder. Even a recorder
        // killed just after the atomic rename has already published its run.
        if path.try_exists().map_err(|e| Error::io(&path, e))? {
            return Ok(());
        }
        setup::write(&path, self)
    }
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
    since: Option<u64>,
    total: Total,
    by_model: Vec<Row>,
    by_lane: Vec<Row>,
    by_card: Vec<Row>,
}

impl Report {
    fn read(dir: &Path) -> Result<Self, Error> {
        let mut since = None;
        let mut total = Total::default();
        let (mut models, mut lanes, mut cards) = (Groups::new(), Groups::new(), Groups::new());
        let entries = match fs::read_dir(dir) {
            Ok(entries) => Some(entries),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(Error::io(dir, e)),
        };
        for entry in entries.into_iter().flatten() {
            let path = entry.map_err(|e| Error::io(dir, e))?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some((_, r)) = setup::read::<Record>(&path)? else {
                continue;
            };
            since = Some(r.ended_at.min(since.unwrap_or(r.ended_at)));
            let card = format!("{}/{}", r.epoch, r.card).to_ascii_lowercase();
            total.add(r.cost_usd);
            models.entry(r.model).or_default().add(r.cost_usd);
            lanes
                .entry(Some(r.lane.as_str().to_ascii_lowercase()))
                .or_default()
                .add(r.cost_usd);
            cards.entry(Some(card)).or_default().add(r.cost_usd);
        }
        Ok(Self {
            since,
            total,
            by_model: ranked(models),
            by_lane: ranked(lanes),
            by_card: ranked(cards),
        })
    }

    fn plain(&self) -> String {
        let mut lines = vec![self.total.plain("Total")];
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

pub(crate) fn show(ctx: &Ctx) -> Result<(), Error> {
    let report = Report::read(&directory()?)?;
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

    #[test]
    fn simultaneous_finishes_of_the_same_launch_publish_two_whole_records() {
        let state = tempfile::tempdir().unwrap();
        let dir = state.path();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for cost in [1.25, 2.5] {
                let barrier = &barrier;
                scope.spawn(move || {
                    let mut record = Record {
                        epoch: "demo".parse().unwrap(),
                        card: "one".into(),
                        lane: "test".parse().unwrap(),
                        launch: "same".parse().unwrap(),
                        harness: None,
                        model: None,
                        effort: None,
                        ended_at: 77,
                        usage: Some(Counts {
                            input_tokens: 1,
                            cached_input_tokens: 0,
                            cache_write_input_tokens: 0,
                            output_tokens: 1,
                        }),
                        cost_usd: Some(cost),
                    };
                    let id = Id::random().unwrap();
                    barrier.wait();
                    record.save(dir, &id).unwrap();
                    // A fallback with less information preserves the original.
                    record.cost_usd = None;
                    record.save(dir, &id).unwrap();
                });
            }
        });
        let report = Report::read(dir).unwrap();
        assert_eq!(report.since, Some(77));
        assert_eq!(report.total.runs, 2);
        assert_eq!(report.total.cost_usd, 3.75);
        assert_eq!(report.by_card.len(), 1);
        assert_eq!(report.by_card[0].total.runs, 2);
    }
}
