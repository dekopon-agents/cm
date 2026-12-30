//! The spend file is append-only. A small journal beside it keeps receipts and
//! freezes any price supplied at import before the first POST can reach the API.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Counts, Price, Record, Reset, Run, RunId};
use crate::api::types::{Problem, ProblemPlainCode, RunPage};
use crate::file_lock::FileLock;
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
        /// Left out when stored. A cm that doesn't know the field reads the line as sent.
        #[serde(default, skip_serializing_if = "Answer::stored")]
        answer: Answer,
    },
}

/// How the API settled a run.
#[derive(Clone, Copy, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Answer {
    #[default]
    Stored,
    /// A session imported before, with something in it or sent with it changed since. The API
    /// keeps what it has.
    Exists,
}

impl Answer {
    fn stored(&self) -> bool {
        *self == Self::Stored
    }
}

fn append(path: &Path, value: &impl Serialize) -> Result<(), Error> {
    let mut bytes =
        serde_json::to_vec(value).map_err(|e| Error::Input(format!("{}: {e}", path.display())))?;
    bytes.push(b'\n');
    let file = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| Error::io(path, e))?;
    FileLock::lock(file)
        .and_then(|lock| lock.file().write_all(&bytes))
        .map_err(|e| Error::io(path, e))
}

/// The latest journal entry of each run.
fn entries(path: &Path) -> Result<BTreeMap<RunId, Entry>, Error> {
    let journal = path.with_extension("delivery");
    let mut entries = BTreeMap::new();
    match File::open(&journal) {
        Ok(log) => {
            let log = FileLock::lock_shared(log).map_err(|e| Error::io(&journal, e))?;
            lines(&journal, log, Position::default(), |_, entry| {
                let (Entry::Sent { id, .. } | Entry::Import { id, .. }) = &entry;
                entries.insert(id.clone(), entry);
                Ok(())
            })?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(Error::io(&journal, e)),
    }
    Ok(entries)
}

impl Record {
    pub(super) fn append(&self, path: &Path) -> Result<(), Error> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        }
        append(path, self)
    }

    pub(crate) async fn enqueue(self, slot: tokens::Slot<'_>) -> Result<Self, Error> {
        let path = super::path()?;
        self.append(&path)?;
        let run = self.clone().into_run(0)?;
        if let Err(error) = post(&path, &run, Delivery::Immediate(slot)).await {
            diagnostic!("cm: run {} kept in outbox: {error}", run.id.as_str());
        }
        Ok(self)
    }

    pub(super) fn into_run(self, offset: u64) -> Result<Run, Error> {
        let counts = self.usage.as_ref();
        let (id, client_version, generation, packet_hash, pins, input_tokens) = match self.delivery
        {
            Some(d) => (
                d.id,
                d.client_version,
                d.generation,
                d.packet_hash,
                d.pins,
                d.input_tokens,
            ),
            None => {
                let Some(launch) = &self.launch else {
                    return Err(Error::Input(format!("no launch at byte {offset}")));
                };
                // The offset distinguishes two finishes of one launch in the same second.
                let key = format!(
                    "{}\n{}\n{}\n{}\n{offset}",
                    self.epoch, self.card, launch, self.ended_at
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
            launch: self.launch.map(String::from),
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

#[derive(Default)]
struct Position {
    offset: u64,
    line: u64,
}

fn lines<T: serde::de::DeserializeOwned>(
    path: &Path,
    lock: FileLock,
    mut position: Position,
    mut visit: impl FnMut(u64, T) -> Result<(), Error>,
) -> Result<Position, Error> {
    let mut reader = BufReader::new(lock.file());
    let mut line = Vec::new();
    loop {
        line.clear();
        let size = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| Error::io(path, e))?;
        if size == 0 {
            return Ok(position);
        }
        position.line += 1;
        let parsed =
            serde_json::from_slice(line.strip_suffix(b"\n").unwrap_or(&line)).map_err(|e| {
                Error::Input(format!("{}: line {}: {e}", path.display(), position.line))
            })?;
        visit(position.offset, parsed)?;
        position.offset += size as u64;
    }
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
    // None only when the file did not exist.
    end: Option<Position>,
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
    let lock = match scan {
        Scan::Push(_) => FileLock::lock(file),
        _ => FileLock::lock_shared(file),
    }
    .map_err(|e| Error::io(path, e))?;
    let journal = path.with_extension("delivery");
    let entries = entries(path)?;
    let end = lines(path, lock, Position::default(), |offset, row: Record| {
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
            // It waits for an admin token, which the loop and `cm spend` go without.
            None if captured(&run) && matches!(scan, Scan::Retry) => return Ok(()),
            None => {}
        }
        if matches!(scan, Scan::Read | Scan::Counter) {
            run.record = serde_json::Value::Null;
        }
        outbox.runs.push(run);
        Ok(())
    })?;
    let length = end.offset;
    outbox.end = Some(end);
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

/// What came of sending a captured run.
pub(super) enum Delivered {
    Settled(Answer),
    /// There is no admin token here, or the API turned down the one there is.
    NoAdmin {
        refused: Option<Error>,
    },
}

/// Whether `cm capture` made the run. Every other has the launch it ran for.
fn captured(run: &Run) -> bool {
    run.launch.is_none()
}

/// A captured run in the outbox.
pub(super) struct Captured {
    pub(super) run: Run,
    /// The API's answer, once it has given one.
    pub(super) settled: Option<Answer>,
}

pub(super) fn captures(path: &Path) -> Result<Vec<Captured>, Error> {
    let mut captures = Vec::new();
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(captures),
        Err(e) => return Err(Error::io(path, e)),
    };
    let lock = FileLock::lock_shared(file).map_err(|e| Error::io(path, e))?;
    let entries = entries(path)?;
    lines(path, lock, Position::default(), |offset, row: Record| {
        let run = row.into_run(offset)?;
        if captured(&run) {
            let settled = match entries.get(&run.id) {
                Some(Entry::Sent { answer, .. }) => Some(*answer),
                Some(Entry::Import { .. }) | None => None,
            };
            captures.push(Captured { run, settled });
        }
        Ok(())
    })?;
    Ok(captures)
}

/// Sends the captured runs the API doesn't have, `own` first, and returns what came of those.
/// The rest are earlier ones, whose failures were told when they were made. That an earlier import
/// stands is told here.
pub(super) async fn deliver(
    path: &Path,
    own: &[RunId],
) -> Result<BTreeMap<RunId, Result<Delivered, Error>>, Error> {
    let pending = (captures(path)?.into_iter()).filter(|capture| capture.settled.is_none());
    let (first, rest): (Vec<_>, Vec<_>) = pending
        .map(|capture| capture.run)
        .partition(|run| own.contains(&run.id));
    let mut answers = BTreeMap::new();
    let mut unanswered = false;
    for run in first {
        let answer = post_captured(path, &run).await;
        unanswered |= answer.as_ref().is_err_and(Error::retried);
        answers.insert(run.id, answer);
    }
    for run in rest {
        if unanswered {
            break;
        }
        match post_captured(path, &run).await {
            Ok(Delivered::Settled(Answer::Exists)) => eprintln!("cm capture: {}", stands(&run)),
            Ok(Delivered::Settled(Answer::Stored) | Delivered::NoAdmin { .. }) => {}
            Err(error) => {
                tracing::debug!("cm: run {} kept in outbox: {error}", run.id.as_str());
                unanswered = error.retried();
            }
        }
    }
    Ok(answers)
}

/// A loop may sign a single run request for either configured reader.
#[derive(Clone, Copy)]
pub(crate) struct Signer<'a> {
    pub epoch: &'a Id,
    pub key: &'a Path,
    pub adjudicate: bool,
    pub preceptor: bool,
}

enum Delivery<'a> {
    Immediate(tokens::Slot<'a>),
    Retry(Option<Signer<'a>>),
}

async fn post(path: &Path, run: &Run, delivery: Delivery<'_>) -> Result<Posted, Error> {
    let epoch: Id = run.epoch.parse().map_err(Error::Input)?;
    let folder = tokens::folder(&epoch)?;
    if !folder.try_exists().map_err(|e| Error::io(&folder, e))? {
        return Ok(Posted::NoFolder);
    }
    let lane: Id = run.stage.parse().map_err(Error::Input)?;
    let client = match delivery {
        Delivery::Immediate(slot) => with(&epoch, slot)?,
        Delivery::Retry(signer) => match (lane.as_str(), signer.filter(|s| *s.epoch == epoch)) {
            ("adjudicate", Some(s)) if s.adjudicate => api::client(Some(&tokens::Token::short(
                s.key,
                &epoch,
                None,
                "adjudicate",
                "run:record-decision:epoch",
            )?))?,
            ("adjudicate", _) => with(&epoch, "adjudicate")?,
            ("preceptor", Some(s)) if s.preceptor => api::client(Some(&tokens::Token::short(
                s.key,
                &epoch,
                Some("preceptor"),
                "preceptor",
                "run:record:lane",
            )?))?,
            _ => match with(&epoch, &lane) {
                Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => {
                    with(&epoch, "run")?
                }
                result => result?,
            },
        },
    };
    store(client, &epoch, run).await?;
    acknowledge(path, run, Answer::Stored)?;
    Ok(Posted::Stored)
}

async fn store(client: api::Client, epoch: &Id, run: &Run) -> Result<(), Error> {
    let stored = call!(client, record_run, epoch.as_str(), run)?;
    if stored.id != run.id.as_str() {
        return Err(Error::BadReply {
            operation: "record_run",
            why: format!("stored {}, expected {}", stored.id, run.id.as_str()),
        });
    }
    Ok(())
}

fn acknowledge(path: &Path, run: &Run, answer: Answer) -> Result<(), Error> {
    let id = run.id.clone();
    append(
        &path.with_extension("delivery"),
        &Entry::Sent { id, answer },
    )
}

/// What `run_exists` means for a captured run.
fn stands(run: &Run) -> String {
    format!(
        "run {}, session {}'s use of {}, was imported before, and that import stands",
        run.id.as_str(),
        run.session.as_deref().unwrap_or("unknown"),
        run.model
    )
}

/// Its stage is no lane, so only an admin token may store it.
async fn post_captured(path: &Path, run: &Run) -> Result<Delivered, Error> {
    let epoch: Id = run.epoch.parse().map_err(Error::Input)?;
    let client = match with(&epoch, "admin") {
        Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => {
            return Ok(Delivered::NoAdmin { refused: None });
        }
        result => result?,
    };
    let answer = match store(client, &epoch, run).await {
        Ok(()) => Answer::Stored,
        Err(Error::Refused(Problem::Plain(p))) if p.code == ProblemPlainCode::RunExists => {
            Answer::Exists
        }
        Err(refused @ Error::Token(_)) => {
            return Ok(Delivered::NoAdmin {
                refused: Some(refused),
            });
        }
        Err(error) => return Err(error),
    };
    acknowledge(path, run, answer)?;
    Ok(Delivered::Settled(answer))
}

/// What a captured run of `epoch` waits for, and how to end the wait.
pub(super) fn admin_token(epoch: &str, refused: Option<&Error>) -> String {
    let refused = refused.map_or_else(String::new, |why| format!(" ({why})"));
    format!(
        "an admin token of epoch {epoch}{refused}: run cm --epoch {epoch} \
         token mint --key <file> --template run:record:all --slot admin --for 10m, then cm spend push"
    )
}

#[derive(Default, Serialize)]
struct Pushed {
    stored: usize,
    unsent: usize,
    /// Captured sessions' runs the API turned down for an earlier import. Left out when none.
    #[serde(skip_serializing_if = "Option::is_none")]
    imported_before: Option<usize>,
}

impl Pushed {
    fn plain(&self) -> String {
        let before = (self.imported_before)
            .map_or_else(String::new, |count| format!(", {count} imported before"));
        format!("{} stored, {} unsent{before}", self.stored, self.unsent)
    }
}

async fn send(path: &Path, pending: Vec<Run>, signer: Option<Signer<'_>>) -> Pushed {
    let mut result = Pushed::default();
    let mut said = false;
    let mut waiting = BTreeSet::new();
    for run in pending {
        let posted = if captured(&run) {
            (post_captured(path, &run).await).map(|delivered| match delivered {
                Delivered::Settled(answer) => Some(answer),
                Delivered::NoAdmin { refused } => {
                    if waiting.insert(run.epoch.clone()) {
                        let token = admin_token(&run.epoch, refused.as_ref());
                        diagnostic!("cm: captured runs wait in the outbox for {token}");
                    }
                    None
                }
            })
        } else {
            (post(path, &run, Delivery::Retry(signer)).await).map(|posted| match posted {
                Posted::Stored => Some(Answer::Stored),
                Posted::NoFolder => None,
            })
        };
        match posted {
            Ok(Some(Answer::Stored)) => result.stored += 1,
            Ok(Some(Answer::Exists)) => {
                let stands = stands(&run);
                diagnostic!("cm: {stands}");
                *result.imported_before.get_or_insert_default() += 1;
            }
            Ok(None) => result.unsent += 1,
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

pub(crate) async fn retry(signer: Option<Signer<'_>>) -> Result<(), Error> {
    let path = super::path()?;
    send(&path, scan(&path, Scan::Retry)?.runs, signer).await;
    Ok(())
}

pub(crate) async fn push(ctx: &Ctx, settings: Option<&Path>) -> Result<(), Error> {
    let path = super::path()?;
    let prices = crate::run::prices(settings)?;
    let result = send(&path, scan(&path, Scan::Push(&prices))?.runs, None).await;
    ctx.show(&result, || result.plain())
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

enum Page<'a> {
    Totals,
    Runs(Option<&'a str>),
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
        page: Page<'_>,
    ) -> Result<Option<RunPage>, Error> {
        let read = async |after: Option<&str>| {
            call!(
                self.client,
                list_runs,
                epoch.as_str(),
                after,
                None,
                since,
                None
            )
        };
        let result = match page {
            Page::Totals => crate::run::start_read(|| read(None)).await,
            Page::Runs(after) => read(after).await,
        };
        match result {
            Ok(page) => Ok(Some(page)),
            Err(error) if no_such_epoch(&error) => Ok(None),
            Err(why) => Err(Error::RunsUnread {
                epoch: epoch.clone(),
                why: Box::new(why),
            }),
        }
    }
}

/// The spend limit's running total for one pass.
pub(crate) struct Counter {
    pub(crate) reset: u64,
    pub(crate) amount: f64,
    pub(crate) sources: Sources,
    end: Option<Position>,
}

impl Counter {
    fn add(&mut self, run: Run) {
        if run.ended >= self.reset {
            self.sources.outbox += 1;
            self.amount += run.cost_usd.unwrap_or_default();
        }
    }

    /// Count every new finish, even if it already has a receipt. The API may
    /// have answered before the worker sent it.
    pub(crate) fn update(mut self) -> Result<Self, Error> {
        let path = super::path()?;
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound && self.end.is_none() => return Ok(self),
            Err(e) => return Err(Error::io(&path, e)),
        };
        let lock = FileLock::lock_shared(file).map_err(|e| Error::io(&path, e))?;
        let start = self.end.take().unwrap_or_default();
        let mut file = lock.file();
        let length = file.metadata().map_err(|e| Error::io(&path, e))?.len();
        if length == start.offset {
            self.end = Some(start);
            return Ok(self);
        }
        if length < start.offset {
            return Err(Error::Input(format!(
                "{}: shortened from {} to {length} bytes",
                path.display(),
                start.offset
            )));
        }
        file.seek(SeekFrom::Start(start.offset))
            .map_err(|e| Error::io(&path, e))?;
        self.end = Some(lines(&path, lock, start, |offset, row: Record| {
            self.add(row.into_run(offset)?);
            Ok(())
        })?);
        Ok(self)
    }
}

/// Read pending runs and remember the end of the file before asking the API.
/// A racing delivery or a lost receipt can then hold starts early, but cannot
/// leave a run out of both totals.
pub(crate) async fn current(token: &Id) -> Result<Counter, Error> {
    let Outbox { runs, since, end } = scan(&super::path()?, Scan::Counter)?;
    let mut counter = Counter {
        reset: since.unwrap_or_default(),
        amount: 0.,
        sources: Sources::default(),
        end,
    };
    for run in runs {
        counter.add(run);
    }
    if let Some(reader) = Reader::all(|| Ok(token))? {
        for epoch in &reader.epochs {
            // Every page carries the totals for the entire selection.
            let Some(page) = reader.page(epoch, since, Page::Totals).await? else {
                continue;
            };
            for stage in page.by_stage.values() {
                counter.sources.api += stage.runs;
                counter.amount += stage.cost_usd.unwrap_or_default();
            }
        }
    }
    Ok(counter)
}

/// Reports need individual runs and can eliminate duplicates by ID.
pub(super) async fn runs(
    path: &Path,
    reader: Option<&Reader>,
    counter: bool,
    mut visit: impl FnMut(Run, Source),
) -> Result<(), Error> {
    let Outbox { runs, since, .. } = scan(path, if counter { Scan::Counter } else { Scan::Read })?;
    let mut seen = BTreeSet::new();
    for (reader, epoch) in reader
        .into_iter()
        .flat_map(|r| r.epochs.iter().map(move |epoch| (r, epoch)))
    {
        let mut after = None;
        let mut cursors = BTreeSet::new();
        while let Some(page) = reader
            .page(epoch, since, Page::Runs(after.as_deref()))
            .await?
        {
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
