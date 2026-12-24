//! The spend file is append-only. A small journal beside it keeps receipts and
//! freezes any price supplied at import before the first POST can reach the API.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Counts, Price, Record, Reset, Run, RunId};
use crate::api::types::RunPage;
use crate::line::no_such_epoch;
use crate::plan::{call, with};
use crate::run::logging::diagnostic;
use crate::{Ctx, Error, Id, api, git, setup, tokens};

#[derive(Deserialize, Serialize)]
enum Entry {
    Import {
        id: RunId,
        client_version: String,
        cost_usd: Option<f64>,
    },
    Sent {
        id: RunId,
    },
}

fn append(path: &Path, value: &impl Serialize) -> Result<(), Error> {
    let mut bytes =
        serde_json::to_vec(value).map_err(|e| Error::Input(format!("{}: {e}", path.display())))?;
    bytes.push(b'\n');
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::io(path, e))?;
    file.lock()
        .and_then(|()| file.write_all(&bytes))
        .map_err(|e| Error::io(path, e))
}

impl Record {
    pub(super) fn append(&self, path: &Path) -> Result<(), Error> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        append(path, self)
    }

    pub(super) async fn enqueue(self) -> Result<Self, Error> {
        let path = super::path()?;
        self.append(&path)?;
        let run = self.clone().into_run(0)?;
        if let Err(error) = post(&path, &run, None).await {
            diagnostic!("cm: run {} kept in outbox: {error}", run.id.as_str());
        }
        Ok(self)
    }

    fn into_run(self, offset: u64) -> Result<Run, Error> {
        let counts = self.usage.as_ref();
        let (id, client_version, generation, packet_hash, pins, input_tokens) = match self.delivery
        {
            Some(d) => (
                d.id,
                d.client_version,
                d.generation,
                Some(d.packet_hash),
                d.pins,
                d.input_tokens,
            ),
            None => {
                // The offset distinguishes two finishes of one launch in the same second.
                let key = format!(
                    "{}\n{}\n{}\n{}\n{offset}",
                    self.epoch, self.card, self.launch, self.ended_at
                );
                let id = git::sha256(key.as_bytes())[..32]
                    .try_into()
                    .map_err(|e| Error::Input(format!("import id: {e}")))?;
                let input = match (self.harness.as_deref(), counts) {
                    (Some("claude-print" | "claude"), Some(c)) => Some(
                        c.input_tokens
                            .checked_add(c.cached_input_tokens)
                            .and_then(|n| n.checked_add(c.cache_write_input_tokens))
                            .ok_or_else(|| {
                                Error::Input(format!("input count overflow at byte {offset}"))
                            })?,
                    ),
                    _ => counts.map(|c| c.input_tokens),
                };
                (id, api::VERSION.to_owned(), None, None, None, input)
            }
        };
        // Reviews were once recorded as `review:<owner/name>@<head>`, which the API refuses.
        // A name that still makes no id stays as it is, and the API's refusal names it.
        let review = self
            .card
            .strip_prefix("review:")
            .and_then(|subject| subject.rsplit_once('@'))
            .and_then(|(repo, head)| super::review(repo, head).ok());
        let card = review.map_or(self.card, String::from);
        Ok(Run {
            id,
            client_version,
            generation,
            packet_hash,
            pins,
            input_tokens,
            epoch: self.epoch.into(),
            card,
            stage: self.lane.into(),
            launch: Some(self.launch.into()),
            session: self.session_id,
            harness: self.harness.unwrap_or_default(),
            model: self.model.unwrap_or_default(),
            effort: self.effort.unwrap_or_default(),
            ended: self.ended_at,
            cached_input_tokens: counts.map(|c| c.cached_input_tokens),
            cache_write_input_tokens: counts.map(|c| c.cache_write_input_tokens),
            output_tokens: counts.map(|c| c.output_tokens),
            cost_usd: self.cost_usd,
            record: self.record,
            shape: self.shape,
        })
    }
}

fn lines<T: serde::de::DeserializeOwned>(
    path: &Path,
    file: File,
    mut visit: impl FnMut(u64, T) -> Result<(), Error>,
) -> Result<u64, Error> {
    let mut offset = 0;
    for (index, line) in BufReader::new(file).split(b'\n').enumerate() {
        let line = line.map_err(|e| Error::io(path, e))?;
        let parsed = serde_json::from_slice(&line)
            .map_err(|e| Error::Input(format!("{}: line {}: {e}", path.display(), index + 1)))?;
        visit(offset, parsed)?;
        offset += line.len() as u64 + 1;
    }
    Ok(offset)
}

enum Scan<'a> {
    Read,
    Counter,
    Retry,
    Push(&'a BTreeMap<String, Price>),
}

#[derive(Default)]
struct Outbox {
    runs: Vec<Run>,
    since: Option<u64>,
}

fn scan(path: &Path, scan: Scan<'_>) -> Result<Outbox, Error> {
    let mut outbox = Outbox::default();
    let mut legacy = None;
    if matches!(scan, Scan::Counter)
        && let Some((modified, reset)) = setup::read(&path.with_extension("reset"))?
    {
        outbox.since = Some(match reset {
            Reset::Time { since } => since,
            Reset::Offset(start) => {
                // At EOF the marker is the only clock we have until a run follows it.
                legacy = Some(start);
                modified
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_err(|e| Error::Input(format!("spend.reset modification time: {e}")))?
                    .as_secs()
            }
        });
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound && legacy.unwrap_or_default() == 0 => {
            return Ok(outbox);
        }
        Err(e) => return Err(Error::io(path, e)),
    };
    // Serialize imports so competing pushes agree on the first price. Never hold
    // a file lock across an API request.
    match scan {
        Scan::Push(_) => file.lock(),
        _ => file.lock_shared(),
    }
    .map_err(|e| Error::io(path, e))?;
    let journal = path.with_extension("delivery");
    let mut entries = BTreeMap::new();
    match File::open(&journal) {
        Ok(log) => {
            log.lock_shared().map_err(|e| Error::io(&journal, e))?;
            lines(&journal, log, |_, entry| {
                let (Entry::Sent { id } | Entry::Import { id, .. }) = &entry;
                entries.insert(id.clone(), entry);
                Ok(())
            })?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(&journal, e)),
    }
    let length = lines(path, file, |offset, row: Record| {
        let old = row.delivery.is_none();
        let mut run = row.into_run(offset)?;
        // Even an acknowledged line can set the boundary for both sources.
        if legacy.is_some_and(|start| offset >= start) {
            outbox.since = Some(run.ended);
            legacy = None;
        }
        match entries.get(&run.id) {
            Some(Entry::Sent { .. }) => return Ok(()),
            Some(Entry::Import {
                client_version,
                cost_usd,
                ..
            }) => {
                run.client_version.clone_from(client_version);
                run.cost_usd = *cost_usd;
            }
            None if old => match scan {
                Scan::Retry => return Ok(()),
                Scan::Read | Scan::Counter => {}
                Scan::Push(prices) => {
                    if run.cost_usd.is_none()
                        && let (Some(price), Some(input_tokens), Some(output_tokens)) =
                            (prices.get(&run.model), run.input_tokens, run.output_tokens)
                    {
                        run.cost_usd = price.cost(&Counts {
                            input_tokens,
                            output_tokens,
                            cached_input_tokens: run.cached_input_tokens.unwrap_or_default(),
                            cache_write_input_tokens: run
                                .cache_write_input_tokens
                                .unwrap_or_default(),
                        });
                    }
                    append(
                        &journal,
                        &Entry::Import {
                            id: run.id.clone(),
                            client_version: run.client_version.clone(),
                            cost_usd: run.cost_usd,
                        },
                    )?;
                }
            },
            None => {}
        }
        if matches!(scan, Scan::Read | Scan::Counter) {
            run.record = serde_json::Value::Null;
        }
        outbox.runs.push(run);
        Ok(())
    })?;
    if let Some(offset) = legacy
        && offset > length
    {
        return Err(Error::SpendResetPastEnd {
            path: path.to_owned(),
            offset,
            length,
        });
    }
    // A line before the offset can end in the very same second.
    if let Some(since) = outbox.since {
        outbox.runs.retain(|run| run.ended >= since);
    }
    Ok(outbox)
}

enum Posted {
    Stored,
    /// This machine has no token folder for the run's epoch, so nothing was sent.
    NoFolder,
}

async fn post(path: &Path, run: &Run, adjudicator: Option<(&Id, &Path)>) -> Result<Posted, Error> {
    let epoch: Id = run.epoch.parse().map_err(Error::Input)?;
    let folder = tokens::folder(&epoch)?;
    if !folder.try_exists().map_err(|e| Error::io(&folder, e))? {
        return Ok(Posted::NoFolder);
    }
    let lane: Id = run.stage.parse().map_err(Error::Input)?;
    let client = match with(&epoch, lane.as_str()) {
        Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => {
            if let Some((active, key)) = adjudicator
                && *active == epoch
                && lane.as_str() == "adjudicate"
            {
                api::client(Some(&tokens::Token::adjudication_retry(active, key)?))?
            } else {
                with(&epoch, "run")?
            }
        }
        result => result?,
    };
    let stored = call!(client, record_run, epoch.as_str(), run)?;
    if stored.id != run.id.as_str() {
        return Err(Error::BadReply {
            operation: "record_run",
            why: format!("stored {}, expected {}", stored.id, run.id.as_str()),
        });
    }
    append(
        &path.with_extension("delivery"),
        &Entry::Sent { id: run.id.clone() },
    )?;
    Ok(Posted::Stored)
}

#[derive(Default, Serialize)]
struct Pushed {
    stored: usize,
    unsent: usize,
}

async fn send(path: &Path, pending: Vec<Run>, adjudicator: Option<(&Id, &Path)>) -> Pushed {
    let mut result = Pushed::default();
    let mut said = false;
    for run in pending {
        match post(path, &run, adjudicator).await {
            Ok(Posted::Stored) => result.stored += 1,
            Ok(Posted::NoFolder) => result.unsent += 1,
            Err(error) => {
                if said {
                    tracing::debug!("cm: run {} kept in outbox: {error}", run.id.as_str());
                } else {
                    diagnostic!("cm: run {} kept in outbox: {error}", run.id.as_str());
                }
                said = true;
                result.unsent += 1;
            }
        }
    }
    result
}

pub(crate) async fn retry(adjudicator: Option<(&Id, &Path)>) -> Result<(), Error> {
    let path = super::path()?;
    send(&path, scan(&path, Scan::Retry)?.runs, adjudicator).await;
    Ok(())
}

pub(crate) async fn push(ctx: &Ctx, settings: Option<&Path>) -> Result<(), Error> {
    let path = super::path()?;
    let prices = crate::run::prices(settings)?;
    let result = send(&path, scan(&path, Scan::Push(&prices))?.runs, None).await;
    ctx.show(&result, || {
        format!("{} stored, {} unsent", result.stored, result.unsent)
    })
}

#[derive(Clone, Copy)]
pub(super) enum Source {
    Api,
    Outbox,
}

#[derive(Default, Serialize)]
pub(crate) struct Sources {
    api: u64,
    outbox: u64,
}

impl Sources {
    pub(super) fn add(&mut self, source: Source) {
        match source {
            Source::Api => self.api += 1,
            Source::Outbox => self.outbox += 1,
        }
    }
}

impl fmt::Display for Sources {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} from API, {} from outbox", self.api, self.outbox)
    }
}

/// Epochs whose runs the API is asked for, all with one read token: the API takes any
/// epoch's for every epoch.
pub(super) struct Reader {
    client: api::Client,
    epochs: Vec<Id>,
}

impl Reader {
    /// `epochs`, read with the read token of `token`, the epoch the command or loop runs in.
    pub(super) fn new(token: &Id, epochs: Vec<Id>) -> Result<Self, Error> {
        Ok(Self {
            client: with(token, "read")?,
            epochs,
        })
    }

    /// Every epoch with a token folder here. With none there is nothing to ask the API, and
    /// no epoch is needed.
    pub(super) fn all<'a>(
        token: impl FnOnce() -> Result<&'a Id, Error>,
    ) -> Result<Option<Self>, Error> {
        let mut epochs = tokens::folders()?;
        // A case-sensitive token directory can hold two spellings of one epoch.
        let mut seen = BTreeSet::new();
        epochs.retain(|epoch| seen.insert(epoch.as_str().to_ascii_lowercase()));
        if epochs.is_empty() {
            return Ok(None);
        }
        Self::new(token()?, epochs).map(Some)
    }

    /// One page of `epoch`'s runs, or `None` for a folder left over from an epoch the API
    /// doesn't know, which has no runs.
    async fn page(
        &self,
        epoch: &Id,
        since: Option<u64>,
        after: Option<&str>,
    ) -> Result<Option<RunPage>, Error> {
        match call!(
            self.client,
            list_runs,
            epoch.as_str(),
            after,
            None,
            since,
            None
        ) {
            Ok(page) => Ok(Some(page)),
            Err(error) if no_such_epoch(&error) => Ok(None),
            Err(why) => Err(Error::RunsUnread {
                epoch: epoch.clone(),
                why: Box::new(why),
            }),
        }
    }
}

/// Read pending runs before the API. A racing delivery or a lost receipt can
/// then hold starts early, but cannot leave a run out of both totals.
pub(crate) async fn current(token: &Id) -> Result<(u64, f64, Sources), Error> {
    let Outbox { runs, since } = scan(&super::path()?, Scan::Counter)?;
    let mut sources = Sources::default();
    let mut amount = 0.;
    for run in runs {
        sources.outbox += 1;
        amount += run.cost_usd.unwrap_or_default();
    }
    if let Some(reader) = Reader::all(|| Ok(token))? {
        for epoch in &reader.epochs {
            // Every page carries the totals for the entire selection.
            let Some(page) = reader.page(epoch, since, None).await? else {
                continue;
            };
            for stage in page.by_stage.values() {
                sources.api += stage.runs;
                amount += stage.cost_usd.unwrap_or_default();
            }
        }
    }
    Ok((since.unwrap_or_default(), amount, sources))
}

/// Reports need individual runs and can eliminate duplicates by ID.
pub(super) async fn runs(
    path: &Path,
    reader: Option<&Reader>,
    counter: bool,
    mut visit: impl FnMut(Run, Source),
) -> Result<(), Error> {
    let Outbox { runs, since } = scan(path, if counter { Scan::Counter } else { Scan::Read })?;
    let mut seen = BTreeSet::new();
    for (reader, epoch) in reader
        .into_iter()
        .flat_map(|r| r.epochs.iter().map(move |epoch| (r, epoch)))
    {
        let mut after = None;
        let mut cursors = BTreeSet::new();
        while let Some(page) = reader.page(epoch, since, after.as_deref()).await? {
            for run in page.runs {
                if !crate::id::same(&run.epoch, epoch.as_str()) {
                    return Err(Error::BadReply {
                        operation: "list_runs",
                        why: format!("expected {epoch}, got {}", run.epoch),
                    });
                }
                if run.ended >= since.unwrap_or_default() && seen.insert(run.id.clone()) {
                    visit(run, Source::Api);
                }
            }
            let Some(next) = page.next else { break };
            if !cursors.insert(next.clone()) {
                return Err(Error::BadReply {
                    operation: "list_runs",
                    why: "repeated page cursor".into(),
                });
            }
            after = Some(next);
        }
    }
    for run in runs {
        if seen.insert(run.id.clone()) {
            visit(run, Source::Outbox);
        }
    }
    Ok(())
}
