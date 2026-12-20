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

    pub(super) async fn enqueue(self) -> Result<(), Error> {
        let path = super::path()?;
        self.append(&path)?;
        let run = self.into_run(0)?;
        if let Err(error) = post(&path, &run, None).await {
            diagnostic!("cm: run {} kept in outbox: {error}", run.id.as_str());
        }
        Ok(())
    }

    fn into_run(self, offset: u64) -> Result<Run, Error> {
        let counts = self.usage.as_ref();
        let (id, client_version, generation, packet_hash, pins, input_tokens) = match self.delivery
        {
            Some(d) => (
                d.id,
                d.client_version,
                Some(d.generation),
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
        Ok(Run {
            id,
            client_version,
            generation,
            packet_hash,
            pins,
            input_tokens,
            epoch: self.epoch.into(),
            card: self.card,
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
            shape: None,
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
    Read(&'a Reset),
    Retry,
    Push(&'a BTreeMap<String, Price>),
}

#[derive(Default)]
struct Outbox {
    runs: Vec<Run>,
    before_reset: BTreeSet<RunId>,
}

fn scan(path: &Path, scan: Scan<'_>) -> Result<Outbox, Error> {
    let mut outbox = Outbox::default();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e)
            if e.kind() == ErrorKind::NotFound
                && !matches!(scan, Scan::Read(Reset::Offset(1..))) =>
        {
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
        if let Scan::Read(reset) = scan {
            match reset {
                Reset::Offset(start) if offset < *start => {
                    outbox.before_reset.insert(run.id);
                    return Ok(());
                }
                Reset::Time { since } if run.ended < *since => return Ok(()),
                _ => {}
            }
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
                Scan::Read(_) => {}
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
        if matches!(scan, Scan::Read(_)) {
            run.record = serde_json::Value::Null;
        }
        outbox.runs.push(run);
        Ok(())
    })?;
    if let Scan::Read(Reset::Offset(offset)) = scan
        && *offset > length
    {
        return Err(Error::SpendResetPastEnd {
            path: path.to_owned(),
            offset: *offset,
            length,
        });
    }
    Ok(outbox)
}

async fn post(path: &Path, run: &Run, adjudicator: Option<(&Id, &Path)>) -> Result<(), Error> {
    let epoch: Id = run.epoch.parse().map_err(Error::Input)?;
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
    )
}

#[derive(Default, Serialize)]
struct Pushed {
    stored: usize,
    unsent: usize,
}

async fn send(path: &Path, pending: Vec<Run>, adjudicator: Option<(&Id, &Path)>) -> Pushed {
    let mut result = Pushed::default();
    for run in pending {
        match post(path, &run, adjudicator).await {
            Ok(()) => result.stored += 1,
            Err(error) => {
                if result.unsent == 0 {
                    diagnostic!("cm: run {} kept in outbox: {error}", run.id.as_str());
                } else {
                    tracing::debug!("cm: run {} kept in outbox: {error}", run.id.as_str());
                }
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

pub(super) fn epochs() -> Result<Vec<Id>, Error> {
    match tokens::readable() {
        Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

/// Snapshot pending runs first. A send racing the read can then appear in
/// both sources, never in neither. The same applies to a lost receipt.
pub(super) async fn runs(
    path: &Path,
    epochs: &[Id],
    counter: bool,
    mut visit: impl FnMut(Run, Source),
) -> Result<u64, Error> {
    let reset = if counter {
        setup::read(&path.with_extension("reset"))?.map(|(_, r)| r)
    } else {
        None
    }
    .unwrap_or(Reset::Offset(0));
    let Outbox {
        runs,
        before_reset: mut seen,
    } = scan(path, Scan::Read(&reset))?;
    let since = match reset {
        Reset::Time { since } => Some(since),
        Reset::Offset(_) => None,
    };
    for epoch in epochs {
        let mut after = None;
        let mut cursors = BTreeSet::new();
        loop {
            let page = call!(
                with(epoch, "read")?,
                list_runs,
                epoch.as_str(),
                after.as_deref(),
                None,
                since,
                None
            )?;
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
    Ok(match reset {
        Reset::Time { since } => since,
        Reset::Offset(offset) => offset,
    })
}
