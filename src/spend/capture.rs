//! `cm capture`: a run cm does not start for a card, sent as those it does. The command is run
//! here, or a finished Claude Code session's file is read.

use std::collections::BTreeMap;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus};

use serde::Serialize;
use serde_json::json;
use tokio::signal::unix::SignalKind;

use super::outbox::{self, Answer, Captured, Delivered};
use super::{Counts, Delivery, Kit, Meter, Price, Record, Run, RunId, Whose};
use crate::harness::evidence::Counted;
use crate::harness::stop::Stops;
use crate::harness::transcript::{self, Replies, Session};
use crate::harness::{self, Ran};
use crate::telemetry::{Failure, Launch, Span};
use crate::{Ctx, Error, Id, api, git};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// The stage to count the run under, such as second-opinion.
    #[arg(long)]
    stage: Id,
    /// The card to count the run under. It need not exist.
    #[arg(long)]
    card: Id,
    /// Runner settings whose [prices] give a Codex run's or an imported session's cost.
    #[arg(long, value_name = "FILE")]
    settings: Option<PathBuf>,
    /// A finished Claude Code session's file, <session-id>.jsonl. Its subagents' files are read
    /// from <session-id>/subagents beside it.
    #[arg(
        value_name = "SESSION-FILE",
        conflicts_with = "command",
        required_unless_present = "command"
    )]
    session: Option<PathBuf>,
    /// The command to run and record.
    #[arg(last = true, value_name = "COMMAND")]
    command: Vec<String>,
}

/// What the caller named.
#[derive(Clone)]
struct Named {
    epoch: Id,
    stage: Id,
    card: Id,
}

pub(crate) async fn run(ctx: &Ctx, args: Args) -> Result<ExitCode, Error> {
    // Read before anything is spent.
    let named = Named {
        epoch: ctx.epoch()?.clone(),
        stage: args.stage,
        card: args.card,
    };
    let prices = crate::run::prices(args.settings.as_deref())?;
    match args.session {
        Some(file) => import(ctx, &named, &prices, &file)
            .await
            .map(|()| ExitCode::SUCCESS),
        None => wrap(&named, &prices, args.command).await,
    }
}

/// Runs the command and ends as it did, whatever becomes of its record.
async fn wrap(
    named: &Named,
    prices: &BTreeMap<String, Price>,
    command: Vec<String>,
) -> Result<ExitCode, Error> {
    let id = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let mut stops = Stops::listen()?;
    let temp = tempfile::tempdir().map_err(|e| Error::io(&std::env::temp_dir(), e))?;
    let work = {
        let (named, id, command) = (named.clone(), id.clone(), command.clone());
        move |cancel: PathBuf| {
            let launch = Launch {
                epoch: named.epoch.as_str(),
                // It has no launch, and a trace is found by one: its run's id stands in.
                id: Some(id.as_str()),
                card: Some(named.card.as_str()),
                card_kind: None,
                lane: named.stage.as_str(),
                account: None,
            };
            let trace = Span::new("cm.capture", launch);
            let ran = harness::wrapped(&command, &trace, launch, &cancel);
            (ran, trace)
        }
    };
    let ((ran, trace), stopped) = stops
        .during("cm capture", &temp.path().join("cancel"), work)
        .await?;
    let mut ran = ran.inspect_err(|_| trace.failed(Failure::Harness))?;
    ran.attempt_id = Some(id.clone());
    let code = match (&ran.status, stopped) {
        (Ran::Exited(status), _) => {
            if status.success() {
                trace.outcome("succeeded");
            } else {
                trace.failed(Failure::WorkerFailed);
            }
            exit(*status)
        }
        (Ran::Cancelled | Ran::Cut { .. }, kind) => {
            trace.outcome("cancelled");
            signalled(kind.unwrap_or(SignalKind::terminate()).as_raw_value())
        }
    };
    // Kept before a signal is listened for again: one may be waiting since the command was stopped.
    let mut kept = || {
        let path = super::path()?;
        finished(named, prices, &command, &mut ran, &trace)?.append(&path)?;
        Ok::<_, Error>((path, run_id(id.as_str())?))
    };
    let (path, run_id) = match kept() {
        Ok(kept) => kept,
        Err(error) => {
            eprintln!("cm capture: run {id} may not be recorded: {error}");
            return Ok(code);
        }
    };
    let sent = outbox::deliver(&path, std::slice::from_ref(&run_id));
    let sent = tokio::select! {
        sent = trace.in_scope(sent) => sent,
        _ = stops.next() => {
            eprintln!("cm capture: stopped while sending. cm spend push sends run {id}");
            return Ok(code);
        }
    };
    match sent {
        Ok(answers) => {
            for answer in answers.into_values() {
                match answer {
                    Ok(Delivered::Settled(_)) => {}
                    Ok(Delivered::NoAdmin { refused }) => {
                        let token = outbox::admin_token(named.epoch.as_str(), refused.as_ref());
                        eprintln!("cm capture: run {id} waits in the outbox for {token}");
                    }
                    Err(error) => {
                        eprintln!("cm capture: run {id} kept in the outbox: {error}. {RETRY}");
                    }
                }
            }
        }
        Err(error) => {
            eprintln!("cm capture: run {id} kept in the outbox: {error}. {RETRY}");
        }
    }
    Ok(code)
}

const RETRY: &str = "The next cm capture or cm spend push sends it again";

fn exit(status: ExitStatus) -> ExitCode {
    match (status.code().map(u8::try_from), status.signal()) {
        (Some(Ok(code)), _) => ExitCode::from(code),
        (_, Some(signal)) => signalled(signal),
        _ => ExitCode::FAILURE,
    }
}

/// As a shell gives a command a signal ended.
fn signalled(signal: i32) -> ExitCode {
    u8::try_from(128 + signal).map_or(ExitCode::FAILURE, ExitCode::from)
}

/// The wrapped command's line, with a word on standard error for what it lacks.
fn finished(
    named: &Named,
    prices: &BTreeMap<String, Price>,
    command: &[String],
    run: &mut harness::Run,
    trace: &Span,
) -> Result<Record, Error> {
    let program = (command.first())
        .and_then(|program| Path::new(program).file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let harness = match (&run.meter, program.as_str()) {
        (Some(Meter::Codex(_)), _) | (None, "codex") => "codex-exec".to_owned(),
        (Some(Meter::Claude(..)), _) | (None, "claude") => "claude-print".to_owned(),
        (None, _) => program,
    };
    let mut lacks = Vec::new();
    let mut note = None;
    if run.seen.counted == Counted::Thread {
        // The total includes earlier turns, which other runs may hold.
        run.meter = None;
        lacks.push("counts");
        note = Some(
            "Codex printed its thread's total, and the thread has other turns than this run's",
        );
    } else if run.meter.is_none() {
        lacks.push("counts");
        note = Some(
            "Counts need --json for codex exec, and --output-format json or stream-json for claude -p",
        );
    }
    let mut known = |what, value: Option<String>| {
        value.unwrap_or_else(|| {
            lacks.push(what);
            String::new()
        })
    };
    let model = known("model", run.seen.model.take());
    let effort = known("effort", run.seen.effort.take());
    trace.text("cm.harness", &harness);
    trace.text("gen_ai.response.model", &model);
    trace.text("cm.effort", &effort);
    let id = run.attempt_id.as_ref().map_or("", Id::as_str);
    if !lacks.is_empty() {
        eprintln!(
            "cm capture: run {id} goes without its {}, which cm could not tell{}",
            lacks.join(", "),
            note.map_or_else(String::new, |note| format!(". {note}"))
        );
    }
    let price = prices.get(&model).copied();
    if matches!(run.meter, Some(Meter::Codex(_))) && !model.is_empty() && price.is_none() {
        eprintln!("cm capture: run {id}: cost unknown because model {model} has no [prices] row");
    }
    let kit = Kit {
        harness,
        model,
        effort,
        price,
    };
    let whose = Whose {
        epoch: &named.epoch,
        card: named.card.clone(),
        lane: &named.stage,
        launch: None,
        generation: None,
        pins: None,
        packet_hash: None,
    };
    super::ended(whose, Some(kit), command, run, trace)
}

fn run_id(text: &str) -> Result<RunId, Error> {
    text.try_into()
        .map_err(|e| Error::Input(format!("run id: {e}")))
}

/// What became of one model's part of a session.
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Stored,
    /// The API or the outbox has an earlier import, which stands.
    ImportedBefore,
    WaitsForAdmin,
    Unsent,
}

#[derive(Serialize)]
struct Row {
    id: String,
    model: String,
    replies: u64,
    input_tokens: Option<u64>,
    output_tokens: u64,
    cost_usd: Option<f64>,
    outcome: Outcome,
}

#[derive(Serialize)]
struct Imported {
    session: Id,
    runs: Vec<Row>,
}

impl Imported {
    fn plain(&self) -> String {
        let rows = self.runs.iter().map(|row| {
            let count = |count: Option<u64>| count.map_or("unknown".to_owned(), |n| n.to_string());
            let cost = row
                .cost_usd
                .map_or("cost unknown".to_owned(), |cost| format!("${cost:.2}"));
            let outcome = match row.outcome {
                Outcome::Stored => "stored",
                Outcome::ImportedBefore => {
                    "this session was imported before, and that import stands"
                }
                Outcome::WaitsForAdmin => "waits for an admin token",
                Outcome::Unsent => "kept in the outbox",
            };
            format!(
                "{}  {} replies  {} in  {} out  {cost}: {outcome}",
                row.model,
                row.replies,
                count(row.input_tokens),
                row.output_tokens
            )
        });
        std::iter::once(format!("Session {}", self.session))
            .chain(rows)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

async fn import(
    ctx: &Ctx,
    named: &Named,
    prices: &BTreeMap<String, Price>,
    file: &Path,
) -> Result<(), Error> {
    let session = transcript::read(file)?;
    if session.unread > 0 {
        eprintln!(
            "cm capture: lines that could not be read, and are left out: {}",
            session.unread
        );
    }
    let path = super::path()?;
    let before = outbox::captures(&path)?;
    let mut rows = Vec::new();
    let mut own = Vec::new();
    for (model, replies) in &session.models {
        let record = line(named, prices, &session, model, replies)?;
        let run = record.clone().into_run(0)?;
        let first = before.iter().find(|capture| capture.run.id == run.id);
        rows.push(match first {
            None => {
                record.append(&path)?;
                (run, None)
            }
            Some(Captured {
                run: first,
                settled,
            }) => {
                let same = same(first, &run)?;
                match settled {
                    // The line that waits is what is sent, with the epoch it was made for.
                    None => (first.clone(), (!same).then_some(Outcome::ImportedBefore)),
                    Some(Answer::Stored) if same => (run, Some(Outcome::Stored)),
                    Some(Answer::Stored | Answer::Exists) => (run, Some(Outcome::ImportedBefore)),
                }
            }
        });
    }
    own.extend(rows.iter().map(|(run, ..)| run.id.clone()));
    let mut answers = outbox::deliver(&path, &own).await?;
    let mut waits = None;
    let mut runs = Vec::new();
    for (run, known) in rows {
        let outcome = match (answers.remove(&run.id), known) {
            (Some(Ok(Delivered::NoAdmin { refused })), _) => {
                waits = Some(outbox::admin_token(&run.epoch, refused.as_ref()));
                Outcome::WaitsForAdmin
            }
            (Some(Err(error)), _) => {
                eprintln!(
                    "cm capture: {} kept in the outbox: {error}. {RETRY}",
                    run.model
                );
                Outcome::Unsent
            }
            (Some(Ok(Delivered::Settled(Answer::Exists))), _) => Outcome::ImportedBefore,
            (Some(Ok(Delivered::Settled(Answer::Stored))) | None, known) => {
                known.unwrap_or(Outcome::Stored)
            }
        };
        runs.push(Row {
            id: run.id.as_str().to_owned(),
            model: run.model,
            replies: run.record["replies"].as_u64().unwrap_or_default(),
            input_tokens: run.input_tokens,
            output_tokens: run.output_tokens.unwrap_or_default(),
            cost_usd: run.cost_usd,
            outcome,
        });
    }
    if let Some(token) = waits {
        eprintln!(
            "cm capture: session {} waits in the outbox for {token}",
            session.id
        );
    }
    let imported = Imported {
        session: session.id,
        runs,
    };
    ctx.show(&imported, || imported.plain())
}

/// Whether two imports are of the same thing, whichever cm made them.
fn same(a: &Run, b: &Run) -> Result<bool, Error> {
    let body = |run: &Run| {
        let mut body = serde_json::to_value(run).map_err(|e| Error::Input(e.to_string()))?;
        body["client_version"].take();
        Ok::<_, Error>(body)
    };
    Ok(body(a)? == body(b)?)
}

/// One model's part of a session. Its counts are partial: Claude Code's own side calls and
/// compaction are not in the file.
fn line(
    named: &Named,
    prices: &BTreeMap<String, Price>,
    session: &Session,
    model: &str,
    replies: &Replies,
) -> Result<Record, Error> {
    let usage = replies.usage.clone();
    let inclusive = Meter::Claude(usage.clone(), None).api();
    let cost_usd = (inclusive.as_ref().zip(prices.get(model))).and_then(|(total, price)| {
        price.cost(&Counts {
            input_tokens: total.input_tokens,
            ..usage.clone()
        })
    });
    let key = format!("{}\n{model}", session.id.as_str().to_ascii_lowercase());
    let record = json!({
        "partial": true,
        "replies": replies.count,
        "usage": {
            "input_tokens": usage.input_tokens,
            "cache_creation_input_tokens": usage.cache_write_input_tokens,
            "cache_read_input_tokens": usage.cached_input_tokens,
            "output_tokens": usage.output_tokens,
        },
        "turns": session.turns,
        "first": session.first,
        "last": session.last,
    });
    Ok(Record {
        epoch: named.epoch.clone(),
        card: named.card.clone().into(),
        lane: named.stage.clone(),
        launch: None,
        harness: Some("claude".into()),
        model: Some(model.to_owned()),
        effort: None,
        session_id: Some(session.id.clone().into()),
        ended_at: replies.last,
        usage: Some(usage),
        cost_usd,
        record,
        // It covers what a person did over a whole session, not one run.
        shape: None,
        delivery: Some(Delivery {
            id: run_id(&git::sha256(key.as_bytes())[..32])?,
            client_version: api::VERSION.into(),
            generation: None,
            packet_hash: None,
            pins: None,
            input_tokens: inclusive.map(|usage| usage.input_tokens),
        }),
    })
}
