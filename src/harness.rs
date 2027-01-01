//! Runs the worker with the packet, keeps its usage, and reads the result from `.cm/`.
//! For Codex exec, cm can supply the result path and schema as command-line options, or,
//! for a session that ends with its own write, the option to run outside a Git checkout.

pub(crate) mod attempt;
pub(crate) mod codex;
mod commands;
pub(crate) mod evidence;
mod reads;
mod refused;
mod shape;
pub(crate) mod stop;
mod stream;
pub(crate) mod transcript;

use std::io::{IsTerminal, Write};
use std::path::Path;
use std::process::ChildStdin;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::Out;
use crate::api::types::{
    CardKind, EngineRow, FindingBody, Pin, RecipePin, RemedyWord, VerdictWord, WaitFor,
};
use crate::error::Error;
use crate::permissions::{self, Line};
use crate::reason::{Decision, Reason};
pub(crate) use crate::spawn::Ran;
use crate::spawn::{HarnessOutput, Spec, leftovers};
use crate::spend::{Counts, Kit, Meter};
use crate::telemetry::{Launch, Span};
use crate::worktree::{PACKET, RESULT, SCHEMA};

use shape::{AddedWrite, Handed, Items, Sent, Session as Transcript, Shape, Unseen};
use stream::Stream;

/// How much of the lease is left at the cutoff: enough to stop the command and report.
pub(crate) const LEFT: u64 = 10 * 60;

/// How long, once the command has ended, its output may take to drain: a shared program it
/// started, holding its standard output, or a slow reader of cm's, does not hold the report
/// up.
const DRAIN: Duration = Duration::from_secs(10);

/// The longest output line read for events, including its newline if present. Longer lines
/// are passed through without being parsed.
const LINE: usize = 16 * 1024 * 1024;

pub struct Run {
    pub attempt_id: Option<crate::Id>,
    pub status: Ran,
    pub meter: Option<Meter>,
    /// None for a wrapped command, which has no packet.
    pub packet_hash: Option<String>,
    pub record: Value,
    /// Codex's thread or the last session Claude printed.
    pub session_id: Option<String>,
    /// What the run did, as counted from what its harness wrote.
    pub(crate) shape: Map<String, Value>,
    pub(crate) last_line: Vec<u8>,
    /// The last message of a turn Codex completed, from its events.
    pub(crate) answer: Option<String>,
    pub(crate) used_tokens: bool,
    pub(crate) seen: evidence::Seen,
    /// How many commands the harness's judge refused.
    pub(crate) refused: u64,
    /// Why this invocation cannot supply a review or preflight verdict.
    no_command: Option<String>,
}

pub(crate) enum Refusal {
    Usage(String),
    SignedOut,
}

#[derive(Deserialize, Serialize)]
struct TurnError {
    message: Option<String>,
    code: Option<Value>,
}

impl Run {
    fn turn_error(&self) -> Option<TurnError> {
        #[derive(Deserialize, Serialize)]
        struct Event {
            #[serde(rename = "type")]
            kind: String,
            error: TurnError,
        }

        let event: Event = crate::strict::subset(&self.last_line).ok()?;
        (event.kind == "turn.failed").then_some(event.error)
    }

    pub(crate) fn failed_turn(&self) -> bool {
        #[derive(Deserialize)]
        struct Event {
            r#type: String,
            is_error: Option<bool>,
        }
        std::str::from_utf8(&self.last_line).is_ok_and(|text| {
            whole::<Event>(text).is_ok_and(|e| {
                e.r#type == "turn.failed" || (e.r#type == "result" && e.is_error == Some(true))
            })
        })
    }

    pub(crate) fn turn_failure(&self) -> Option<String> {
        self.turn_error()?.message
    }

    /// Match the provider's final event, never text in a reply or a partial stream.
    pub(crate) fn account_refusal(&self, account: &str) -> Option<Refusal> {
        let Ran::Exited(status) = self.status else {
            return None;
        };
        let code = status.code()?;
        if account == "codex" {
            let error = self.turn_error()?;
            const REUSED: &str = "refresh_token_reused";
            if code != 0
                && (error.code.as_ref().and_then(Value::as_str) == Some(REUSED)
                    || error.message.as_deref().is_some_and(|message| {
                        message
                            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .any(|word| word == REUSED)
                    }))
            {
                return Some(Refusal::SignedOut);
            }
            let message = error.message?;
            return message
                .starts_with("You've hit your usage limit")
                .then_some(Refusal::Usage(message));
        }
        if !account.starts_with("claude:") || code != 1 {
            return None;
        }
        #[derive(Deserialize)]
        struct ResultLine {
            r#type: String,
            is_error: bool,
            api_error_status: Value,
            api_error: Option<String>,
            total_cost_usd: Option<Value>,
            result: Option<String>,
        }
        let event = whole::<ResultLine>(std::str::from_utf8(&self.last_line).ok()?).ok()?;
        if event.r#type != "result" || !event.is_error {
            return None;
        }
        if event.api_error_status.is_null()
            && event.total_cost_usd.as_ref().and_then(Value::as_f64) == Some(0.0)
            && event.result.as_deref()
                == Some("Failed to authenticate: OAuth session expired and could not be refreshed")
        {
            return Some(Refusal::SignedOut);
        }
        let error = event.api_error?;
        (event.api_error_status == 429 && error == "usage_limit_reached")
            .then(|| Refusal::Usage(event.result.unwrap_or(error)))
    }

    /// Only a final Codex failure identifies a refusal. Cancellation, a cutoff or a signal can
    /// leave the event stream incomplete. Keep the original line for the operator.
    pub fn codex_refusal(&self) -> Option<&str> {
        const PREFIXES: [&str; 2] = [
            "Invalid prompt: your prompt was flagged as potentially violating our usage policy",
            "This content was flagged for possible cybersecurity risk.",
        ];
        if !matches!(self.status, Ran::Exited(status) if status.code().is_some()) {
            return None;
        }
        let message = self.turn_failure()?;
        if !PREFIXES.iter().any(|prefix| message.starts_with(prefix)) {
            return None;
        }
        std::str::from_utf8(&self.last_line).ok()?.lines().next()
    }
}

/// How the command's run ends: by when, and how it is read, which decides what cm adds to a
/// Codex exec command.
#[derive(Clone, Copy)]
pub(crate) enum Ends<'a> {
    /// A claim's worker, cut with ten minutes of its lease left (never on a person's lane):
    /// Codex writes its last message to `.cm/result.json`, held to `.cm/result.schema.json`.
    WithResult {
        /// Announce a manual change of profile only once the harness starts.
        switch: Option<&'a str>,
        cancel: Option<&'a Path>,
        lease_until: Option<u64>,
        generation: u64,
        pins: &'a [Pin],
        kit: Option<&'a Kit>,
        retry_of: Option<&'a crate::Id>,
        /// Text for the worker's standard input after the packet, which stays as handed out.
        added: Option<&'a str>,
        /// Where the worker's standard output is passed on.
        out: Out,
    },
    /// A standalone review has no lease. Reserve stdout for its receipt.
    Review { kit: &'a Kit, cancel: &'a Path },
    /// A draft check has no lease and reserves stdout for the verdict.
    Draft {
        cancel: &'a Path,
        check: &'a str,
        pins: &'a [RecipePin],
        engine: &'a EngineRow,
    },
    /// The harness writes a private file. Only accounting leaves the session.
    Private { until: u64, kit: &'a Kit },
    /// A session that ends with a write of its own, cut ten minutes before `until`, in a
    /// folder that is no Git checkout: Codex is given no result file and skips its checkout
    /// check.
    WithWrite {
        until: u64,
        generation: u64,
        pins: &'a [Pin],
        kit: &'a Kit,
        opened: Option<u64>,
    },
}

impl<'a> Ends<'a> {
    /// A command supplied by hand has no kit, even when it uses a metered login.
    fn configured_harness(self) -> Option<&'a str> {
        match self {
            Self::WithResult { kit, .. } => kit.map(|k| k.harness.as_str()),
            Self::Review { kit, .. } | Self::Private { kit, .. } | Self::WithWrite { kit, .. } => {
                Some(&kit.harness)
            }
            Self::Draft { engine, .. } => Some(&engine.harness),
        }
    }

    /// What the worker's standard input holds after the packet.
    fn added(self) -> &'a str {
        match self {
            Self::WithResult { added, .. } => added.unwrap_or_default(),
            Self::Private { .. }
            | Self::Review { .. }
            | Self::Draft { .. }
            | Self::WithWrite { .. } => "",
        }
    }
}

/// Step 5: the command, its permissions filled in, in a process group of its own in `dir`, with
/// the packet and any added text on its standard input and its standard output passed through.
/// With ten minutes of the lease left (none on a person's lane) or on cancellation the group gets
/// TERM and a grace period before KILL. On normal exit, remaining group members are killed. Then
/// everything else the run started is ended, whatever its group (see [`leftovers`]). Returns how
/// it ended and step 6's usage: the last line it printed with counts from Codex or Claude's JSON
/// output before the cutoff, or before normal completion on an uncut run. The session is read from
/// the same lines, and the run's shape from them and what the harness left on disk.
pub fn ran(
    dir: &Path,
    command: &Line,
    profile: Option<&Path>,
    trace: &Span,
    launch: Launch<'_>,
    ends: Ends<'_>,
    authorize: impl FnOnce() -> Result<(), Error>,
) -> Result<Run, Error> {
    let mut command = command.laid(dir, !matches!(ends, Ends::WithWrite { .. }))?;
    let commands = match (ends, launch.card_kind) {
        (Ends::WithResult { .. }, Some(CardKind::Review | CardKind::Preflight))
        | (Ends::Draft { .. }, _) => {
            let harness = ends.configured_harness().or(match launch.account {
                Some("codex") => Some("codex-exec"),
                _ if launch.claude(None) => Some("claude-print"),
                _ => None,
            });
            if harness == Some("claude-print") {
                commands::stream_json(&mut command);
            }
            Some(commands::Commands::new(harness))
        }
        _ => None,
    };
    let [program, args @ ..] = &command[..] else {
        return Err(Error::Input("no command to run".to_owned()));
    };
    let packet = dir.join(PACKET);
    let packet = std::fs::read(&packet).map_err(|e| Error::io(&packet, e))?;
    let mut command = Spec::new(program);
    let _codex_home = (ends.configured_harness() == Some("codex-exec"))
        .then(|| codex::agent_home(&mut command, dir))
        .transpose()?;
    if let Some(profile) = profile {
        command.env("CLAUDE_CONFIG_DIR", profile);
    }
    let executable = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str());
    let options = match args {
        [exec, options @ ..] if exec == "exec" && executable == Some("codex") => {
            let options_only = || options.iter().take_while(|arg| *arg != "--");
            command.arg(exec);
            if (commands.is_some() || matches!(ends, Ends::Private { .. }))
                && !options_only().any(|arg| arg == "--json")
            {
                command.arg("--json");
            }
            match ends {
                // Review sets both destinations itself.
                Ends::Review { .. } | Ends::Private { .. } => {}
                Ends::WithResult { .. } | Ends::Draft { .. } => {
                    if !options_only().any(|arg| {
                        arg.starts_with("-o")
                            || arg == "--output-last-message"
                            || arg.starts_with("--output-last-message=")
                    }) {
                        command.args(["--output-last-message", RESULT]);
                        if !options_only().any(|arg| {
                            arg == "--output-schema" || arg.starts_with("--output-schema=")
                        }) {
                            command.args(["--output-schema", SCHEMA]);
                        }
                    }
                }
                Ends::WithWrite { .. } => {
                    if !options_only().any(|arg| arg == "--skip-git-repo-check") {
                        command.arg("--skip-git-repo-check");
                    }
                }
            }
            options
        }
        _ => args,
    };
    command.current_dir(dir);
    let packet_hash = crate::git::sha256(&packet);
    let (lease_until, cancel) = match ends {
        Ends::WithResult {
            lease_until,
            cancel,
            ..
        } => (lease_until, cancel),
        Ends::Private { until, .. } | Ends::WithWrite { until, .. } => (Some(until), None),
        Ends::Review { cancel, .. } | Ends::Draft { cancel, .. } => (None, Some(cancel)),
    };
    let harness = Harness {
        dir,
        profile,
        command,
        program,
        options,
        trace,
        launch,
        commands,
        attempt: attempt::begin(launch, ends, &packet_hash),
        ends: Some(ends),
        cutoff: lease_until.map(|end| end.saturating_sub(LEFT)),
        cancel,
    };
    let switch = match ends {
        Ends::WithResult { switch, .. } => switch,
        _ => None,
    };
    let packet_bytes = packet.len();
    let added = ends.added().to_owned();
    let added_bytes = added.len();
    let outcome = Arc::new(OnceLock::new());
    let writer = Arc::clone(&outcome);
    let feed = move |mut stdin: ChildStdin| {
        let sent = stdin
            .write_all(&packet)
            .and_then(|()| stdin.write_all(added.as_bytes()));
        writer.get_or_init(|| match sent {
            Ok(()) => AddedWrite::Complete,
            Err(_) => AddedWrite::Failed,
        });
        if let Err(cause) = sent
            && added_bytes > 0
        {
            eprintln!(
                "cm work: the agent closed its standard input before all {added_bytes} added bytes: {cause}"
            );
        }
    };
    // A surviving reader can hold stdin open indefinitely. Never wait for the writer.
    let mut run = supervise(harness, authorize, switch, feed, || {
        Some(Sent {
            packet_bytes,
            added_bytes,
            added_write: (added_bytes > 0)
                .then(|| outcome.get().copied().unwrap_or(AddedWrite::Unknown)),
        })
    })?;
    if matches!(ends, Ends::Review { .. } | Ends::Draft { .. })
        && let Some(account) = launch.account
        && matches!(run.account_refusal(account), Some(Refusal::SignedOut))
    {
        crate::run::Logins::default().worker_signed_out(account);
    }
    run.packet_hash = Some(packet_hash);
    if run.refused > 0 {
        eprintln!(
            "cm: the harness refused {}. {} is the place to allow them",
            permissions::commands(run.refused),
            permissions::FILE
        );
    }
    Ok(run)
}

/// A command cm did not choose, run as [`ran`] runs a worker's: in this folder, with cm's own
/// standard input, no packet, no attempt record and no option of cm's but the trace's.
pub(crate) fn wrapped(
    command: &[String],
    trace: &Span,
    launch: Launch<'_>,
    cancel: &Path,
) -> Result<Run, Error> {
    let [program, options @ ..] = command else {
        return Err(Error::Input("no command to run".to_owned()));
    };
    let harness = Harness {
        dir: Path::new("."),
        profile: None,
        command: Spec::new(program),
        program,
        options,
        trace,
        launch,
        commands: None,
        attempt: None,
        ends: None,
        cutoff: None,
        cancel: Some(cancel),
    };
    if std::io::stdin().is_terminal() {
        eprintln!("cm capture: the command also gets what you type here, until Ctrl-D");
    }
    // The command is in a process group of its own, where reading a terminal would stop it.
    supervise(
        harness,
        || Ok(()),
        None,
        |mut stdin| {
            let copied = std::io::copy(&mut std::io::stdin().lock(), &mut stdin);
            // A command need not read all it is given.
            if let Err(cause) = copied
                && cause.kind() != std::io::ErrorKind::BrokenPipe
            {
                eprintln!("cm capture: passing on standard input: {cause}");
            }
        },
        || None,
    )
}

/// What becomes of the command's standard output once it is read.
#[derive(Clone, Copy, PartialEq)]
enum Output {
    Private,
    /// cm's own is for what cm prints.
    Kept,
    /// Passed to this one of cm's, whose reader gets [`DRAIN`] to take the end of it.
    Passed(Out),
    /// Passed to cm's, however slow its reader, until a cancellation.
    Whole,
}

/// One supervised harness command.
struct Harness<'a> {
    /// Where the command runs.
    dir: &'a Path,
    /// The login's config directory. None is the one Claude inherits from cm.
    profile: Option<&'a Path>,
    /// The program with what comes before `options`.
    command: Spec,
    program: &'a str,
    options: &'a [String],
    trace: &'a Span,
    launch: Launch<'a>,
    commands: Option<commands::Commands>,
    attempt: Option<attempt::Attempt>,
    ends: Option<Ends<'a>>,
    cutoff: Option<u64>,
    cancel: Option<&'a Path>,
}

fn supervise(
    harness: Harness<'_>,
    authorize: impl FnOnce() -> Result<(), Error>,
    switch: Option<&str>,
    feed: impl FnOnce(ChildStdin) + Send + 'static,
    sent: impl FnOnce() -> Option<Sent>,
) -> Result<Run, Error> {
    let Harness {
        dir,
        profile,
        mut command,
        program,
        options,
        trace,
        launch,
        mut commands,
        attempt,
        ends,
        cutoff,
        cancel,
    } = harness;
    let executable = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str());
    if launch.claude(executable) {
        // Claude's `git fsmonitor--daemon`, started to show what each command changed, can
        // outlive it and hold hundreds of megabytes.
        command.env("CLAUDE_CODE_BASH_EDIT_DIFF", "0");
    }
    let output = match ends {
        Some(Ends::Private { .. }) => Output::Private,
        Some(Ends::Draft { .. } | Ends::Review { .. }) => Output::Kept,
        Some(Ends::WithResult { out, .. }) => Output::Passed(out),
        Some(Ends::WithWrite { .. }) => Output::Passed(Out::Stdout),
        None => Output::Whole,
    };
    let private = output == Output::Private;
    if private {
        command.silence_stderr();
        // An unset token directory would fall back to the operator's.
        command.env("CM_TOKEN_DIR", "/dev/null");
    }
    let relay = trace.harness_child(&mut command, executable, options, launch, private);
    let mut stream =
        (!private && trace.on() && launch.claude(executable)).then(|| Stream::new(trace, launch));
    let since = SystemTime::now();
    #[cfg(target_os = "linux")]
    let disk = if trace.on() && matches!(ends, Some(Ends::WithResult { .. } | Ends::Review { .. }))
    {
        crate::telemetry::host::Bytes::read()
    } else {
        None
    };
    // Wrapped commands have no packet. What a person's own command leaves is theirs.
    let mut child = ends
        .as_ref()
        .map(|_| leftovers::Run::new(launch.id, launch.card))
        .transpose()
        .and_then(|run| command.supervised(program, run, authorize))
        .inspect_err(|error| {
            if let Some(start) = &attempt {
                start.not_started(error);
            }
        })?;
    let started = Instant::now();
    if let Some(message) = switch {
        eprintln!("cm work: {message}");
    }
    let mut evidence = evidence::Events::default();
    let mut items = Items::default();
    let mut refused = refused::Refused::default();
    if let Some(stdin) = child.take_stdin() {
        std::thread::spawn(move || feed(stdin));
    }
    let to = match output {
        Output::Passed(out) => out,
        Output::Private | Output::Kept | Output::Whole => Out::Stdout,
    };
    // A slow reader of cm's stdout holds up the writer alone.
    let (pass, passed) = std::sync::mpsc::channel::<Vec<u8>>();
    let (shown, written) = std::sync::mpsc::channel::<()>();
    // The stream stays locked while chunks are waiting, so nothing cm says of its own
    // comes inside what was read; it is let go when none is, so an idle pipe holds nothing up.
    std::thread::spawn(move || {
        let _shown = shown;
        while let Ok(chunk) = passed.recv() {
            let mut out: Box<dyn Write> = match to {
                Out::Stdout => Box::new(std::io::stdout().lock()),
                Out::Stderr => Box::new(std::io::stderr().lock()),
            };
            let mut next = Some(chunk);
            while let Some(chunk) = next {
                let _ = out.write_all(&chunk).and_then(|()| out.flush());
                next = passed.try_recv().ok();
            }
        }
    });
    let (mut last, mut line, mut long, mut cut) = (None, Vec::new(), false, false);
    let mut session_id = None;
    let mut thread = None;
    let mut read = |line: &[u8]| {
        if let Some(stream) = &mut stream {
            stream.read(line);
        }
        if let Some(commands) = &mut commands {
            commands.read(line);
        }
        evidence.read(line);
        if !private {
            items.read(line);
            refused.read(line);
        }
        if let Ok(text) = std::str::from_utf8(line)
            && let Ok(event) = whole::<Session>(text)
        {
            if event.kind.as_deref() == Some("thread.started")
                && let Some(id) = event.thread_id
            {
                thread = Some((id, json_line(line)));
            } else if let Some(id) = event.session_id {
                session_id = Some(id);
            }
        }
        usage(line).map(|meter| (meter, json_line(line)))
    };
    let waited = child.wait(program, cutoff, cancel, DRAIN, |event| match event {
        HarnessOutput::Cutoff => cut = true,
        HarnessOutput::Bytes(bytes) => {
            if matches!(output, Output::Passed(_) | Output::Whole)
                && let Err(cause) = pass.send(bytes.to_vec())
            {
                eprintln!("cm work: passing on the agent's stdout: {cause}");
            }
            if cut {
                return;
            }
            for part in bytes.split_inclusive(|b| *b == b'\n') {
                // Retain the completed line until another starts, even across reads.
                if line.ends_with(b"\n") {
                    last = read(&line).or(last.take());
                    line.clear();
                }
                let needed = line.len() + part.len();
                if long || needed > LINE {
                    long = !part.ends_with(b"\n");
                    line.clear();
                    continue;
                }
                if needed > line.capacity() {
                    let capacity = needed.max(2 * line.capacity()).min(LINE);
                    line.reserve_exact(capacity - line.len());
                }
                line.extend_from_slice(part);
            }
        }
    });
    // Linux includes a child's I/O in our counters once we have reaped it.
    #[cfg(target_os = "linux")]
    if let Some(before) = disk {
        before.record(trace);
    }
    last = read(&line).or(last);
    if let Some(stream) = stream {
        stream.finish();
    }
    let used_tokens = evidence.used_tokens;
    let (evidence, seen, model_calls) = evidence.finish();
    let attempt_id = attempt.map(|start| {
        start.finish(attempt::Status::Terminal {
            outcome: attempt::Outcome::from(waited.as_ref().map(|(status, ..)| status)),
            evidence: Box::new(evidence),
        });
        start.id
    });
    let (ran, ended, drain_end) = waited?;
    drop(relay);
    drop(pass);
    // The writer finishes after the reader closes its channel and the last chunk is passed on.
    if output == Output::Whole {
        while written.recv_timeout(Duration::from_millis(20)) == Err(RecvTimeoutError::Timeout)
            && !cancel.is_some_and(Path::exists)
        {}
    }
    let _ = written.recv_timeout(drain_end.saturating_duration_since(Instant::now()));
    let handed = Handed {
        wall_ms: ended.duration_since(started).as_millis() as u64,
        sent: sent(),
    };
    let answer = items.answer.take();
    let codex = thread.is_some() || launch.account.or(executable) == Some("codex");
    let shape = if private {
        Shape::unseen(handed, &Unseen::Harness, Ok(0))
    } else if codex {
        Shape::new(handed, model_calls, items.tools(dir), refused.count())
    } else if launch.claude(executable) || session_id.is_some() {
        let transcript = Transcript {
            worktree: dir,
            profile,
            id: session_id.as_deref(),
            started: since,
        };
        match transcript.read() {
            Ok((replies, tools)) => Shape::new(handed, Ok(replies), Ok(tools), refused.count()),
            Err(why) => Shape::unseen(handed, &why, refused.count()),
        }
    } else {
        Shape::unseen(handed, &Unseen::Harness, refused.count())
    };
    let shape = shape.traced(trace).unwrap_or_else(|error| {
        eprintln!("cm: could not keep the run's shape: {error}");
        Map::new()
    });
    let (meter, mut record) = last.unzip();
    if let Some((id, started)) = thread {
        session_id = Some(id);
        record = Some(Value::Array(
            std::iter::once(started).chain(record).collect(),
        ));
    }
    Ok(Run {
        attempt_id,
        status: ran,
        packet_hash: None,
        record: if private {
            Value::Null
        } else {
            record.unwrap_or_default()
        },
        meter,
        session_id,
        shape,
        last_line: line,
        answer,
        used_tokens,
        seen,
        refused: refused.seen(),
        no_command: commands.and_then(|c| c.blocked(executable.unwrap_or("reader"))),
    })
}

#[derive(Deserialize)]
struct ClaudeCounts {
    input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    output_tokens: u64,
}

impl From<ClaudeCounts> for Counts {
    fn from(usage: ClaudeCounts) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cache_read_input_tokens,
            cache_write_input_tokens: usage.cache_creation_input_tokens,
            output_tokens: usage.output_tokens,
        }
    }
}

/// Claude's top-level usage can omit earlier replies and subagents. Only a
/// complete breakdown can replace it, even when there's just one model.
fn model_counts(models: &Value) -> Option<Counts> {
    let models = models.as_object().filter(|m| !m.is_empty())?;
    let sum = |key: &str| {
        models.values().try_fold(0_u64, |total, model| {
            total.checked_add(model[key].as_u64()?)
        })
    };
    Some(Counts {
        input_tokens: sum("inputTokens")?,
        cached_input_tokens: sum("cacheReadInputTokens")?,
        cache_write_input_tokens: sum("cacheCreationInputTokens")?,
        output_tokens: sum("outputTokens")?,
    })
}

/// Keep each harness's input convention and the cost on the same line as the counts.
fn usage(line: &[u8]) -> Option<Meter> {
    #[derive(Deserialize)]
    struct Codex {
        #[serde(deserialize_with = "object")]
        usage: Counts,
    }

    #[derive(Deserialize)]
    struct Claude {
        #[serde(default)]
        r#type: Value,
        usage: Option<Value>,
        #[serde(default, rename = "modelUsage")]
        models: Value,
        total_cost_usd: Option<Value>,
    }

    let line = std::str::from_utf8(line).ok()?;
    if let Ok(line) = whole::<Codex>(line) {
        return Some(Meter::Codex(line.usage));
    }
    let line = whole::<Claude>(line).ok()?;
    let cost = line
        .total_cost_usd
        .and_then(|v| v.as_f64())
        .filter(|v| *v >= 0.);
    let meter = |counts| {
        let meter = Meter::Claude(counts, cost);
        meter.api()?;
        Some(meter)
    };
    if line.r#type == "result"
        && let Some(total) = model_counts(&line.models).and_then(meter)
    {
        return Some(total);
    }
    let usage: ClaudeCounts = object(line.usage?).ok()?;
    meter(usage.into())
}

/// A stopped run may have named its session without printing any counts.
#[derive(Deserialize)]
struct Session {
    #[serde(rename = "type")]
    kind: Option<String>,
    session_id: Option<String>,
    thread_id: Option<String>,
}

fn json_line(line: &[u8]) -> Value {
    serde_json::from_slice(line).unwrap_or_else(|error| {
        eprintln!("cm: could not keep harness JSON: {error}");
        Value::Null
    })
}

/// A line that is one JSON object and nothing else.
fn whole<'de, T: Deserialize<'de>>(line: &'de str) -> serde_json::Result<T> {
    let mut json = serde_json::Deserializer::from_str(line);
    let result = object(&mut json)?;
    json.end()?;
    Ok(result)
}

/// Require an object before decoding a struct. Serde also accepts positional arrays by
/// default. Unused keys such as Claude's `result` are skipped without building a JSON tree.
fn object<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(json: D) -> Result<T, D::Error> {
    struct Object<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a JSON object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }

    json.deserialize_map(Object(std::marker::PhantomData))
}

#[cfg(test)]
mod tests {
    use super::{Ran, Run, usage};
    use serde_json::json;
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;

    fn finished_run() -> Run {
        Run {
            attempt_id: None,
            status: Ran::Exited(ExitStatus::from_raw(0)),
            packet_hash: None,
            record: serde_json::Value::Null,
            meter: None,
            session_id: None,
            answer: None,
            shape: serde_json::Map::new(),
            used_tokens: false,
            seen: Default::default(),
            refused: 0,
            no_command: None,
            last_line: Vec::new(),
        }
    }

    #[test]
    fn a_wait_needs_just_one_fact_and_a_note() {
        for result in [
            json!({"until":{"live":"app"}}),
            json!({"until":{"live":" "},"note":"check"}),
            json!({"until":{"released":"lib","version":""},"note":"check"}),
            json!({"until":{"after":""},"note":"check"}),
            json!({"until":{"released":"lib"},"note":" "}),
            json!({"until":{"live":"app","after":"2030-01-01T00:00:00Z"},"note":"check"}),
            json!({"until":{"live":"app","released":"lib"},"note":"check"}),
            json!({"until":{"after":"2030-01-01T00:00:00Z","version":"1"},"note":"check"}),
            json!({"until":{"version":"1"},"note":"check"}),
            json!({"until":{"live":"app"},"note":"check","ask":"why?"}),
            json!({"until":{"live":"app"},"note":"check","summary":"done"}),
            json!({"until":{"live":"app"},"note":"check","adopt":["rule/r=rule.md"]}),
            json!({"until":{"live":"app","unexpected":true},"note":"check"}),
            json!({"until":"pull","note":"check"}),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(super::RESULT);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, result.to_string()).unwrap();
            let super::Outcome::Invalid(reason) =
                super::said(dir.path(), super::CardKind::Work, "worker", &finished_run())
            else {
                panic!("accepted {result}");
            };
            let cause = if result["until"].is_string() {
                "does not match"
            } else if result["until"].get("unexpected").is_some() {
                "unexpected"
            } else {
                "needs one condition"
            };
            assert!(reason.contains(cause), "{result}: {reason}");
        }
    }

    #[test]
    fn codex_refusal_needs_the_exact_event_and_message_prefix_at_normal_exit() {
        check_codex_refusal(
            "Invalid prompt: your prompt was flagged as potentially violating our usage policy",
        );
        check_codex_refusal("This content was flagged for possible cybersecurity risk.");
    }

    fn check_codex_refusal(prefix: &str) {
        let event = json!({"type":"turn.failed","error":{"message":prefix}});
        let raw = format!("  {event}  ");
        let mut run = finished_run();
        run.last_line = format!("{raw}\r\n").into_bytes();
        assert_eq!(run.codex_refusal(), Some(raw.as_str()));
        for other in [
            json!({"type":"error","error":{"message":prefix}}),
            json!({"type":"turn.failed","message":prefix}),
            json!({"type":"turn.failed","error":[prefix]}),
            json!({"type":"turn.failed","error":{"message":format!("quoted {prefix}")}}),
            json!({"type":"turn.failed","error":{"message":"Invalid prompt"}}),
            json!({"type":"turn.failed","error":{"message":"This content was flagged for possible cybersecurity risk"}}),
        ] {
            run.last_line = other.to_string().into_bytes();
            assert_eq!(run.codex_refusal(), None, "{other}");
        }
        run.last_line = raw.into_bytes();
        run.status = Ran::Exited(ExitStatus::from_raw(libc::SIGTERM));
        assert_eq!(run.codex_refusal(), None);
        run.status = Ran::Cut {
            cutoff: 0,
            program: "codex".into(),
        };
        assert_eq!(run.codex_refusal(), None);
        run.status = Ran::Cancelled;
        assert_eq!(run.codex_refusal(), None);
    }

    #[test]
    fn incomplete_runs_cannot_refuse_an_account() {
        let mut run = Run {
            attempt_id: None,
            status: Ran::Exited(ExitStatus::from_raw(256)),
            packet_hash: None,
            record: serde_json::Value::Null,
            meter: None,
            session_id: None,
            answer: None,
            shape: serde_json::Map::new(),
            used_tokens: false,
            seen: Default::default(),
            refused: 0,
            no_command: None,
            last_line:
                json!({"type":"turn.failed","error":{"message":"You've hit your usage limit"}})
                    .to_string()
                    .into_bytes(),
        };
        assert!(run.account_refusal("codex").is_some());
        assert!(run.account_refusal("claude:blue").is_none());
        let limit = run.last_line.clone();
        for line in [
            limit,
            br#"{"type":"turn.failed","error":{"message":"refresh_token_reused"}}"#.to_vec(),
            br#"{"type":"turn.failed","error":{"code":"refresh_token_reused"}}"#.to_vec(),
        ] {
            run.last_line = line;
            run.status = Ran::Exited(ExitStatus::from_raw(256));
            assert!(run.account_refusal("codex").is_some());
            for status in [
                Ran::Cancelled,
                Ran::Exited(ExitStatus::from_raw(libc::SIGTERM)),
                Ran::Cut {
                    cutoff: 1,
                    program: "codex".into(),
                },
            ] {
                run.status = status;
                assert!(run.account_refusal("codex").is_none());
            }
        }
        run.status = Ran::Exited(ExitStatus::from_raw(256));
        for other in [
            json!({"type":"turn.completed","error":{"code":"refresh_token_reused"}}),
            json!({"type":"turn.failed","error":{"message":"not_refresh_token_reused"}}),
            json!({"type":"item.completed","item":{"text":"refresh_token_reused"}}),
        ] {
            run.last_line = other.to_string().into_bytes();
            assert!(run.account_refusal("codex").is_none());
        }
    }

    #[test]
    fn reads_only_complete_codex_and_claude_usage() {
        ignores_lines_without_complete_usage();
        let codex = br#"{"type":"turn.completed","usage":{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4,"reasoning_output_tokens":1}}"#;
        let claude = br#"{"type":"result","usage":{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":8,"output_tokens":4,"service_tier":"standard"},"result":"Done"}"#;
        for (harness, line) in [("codex", &codex[..]), ("claude", &claude[..])] {
            let counts = usage(line)
                .and_then(|m| m.api())
                .unwrap_or_else(|| panic!("no usage for {harness}"));
            assert_eq!(counts.input_tokens, 21, "{harness}");
            assert_eq!(counts.cached_input_tokens, 8, "{harness}");
            assert_eq!(counts.output_tokens, 4, "{harness}");
        }
    }

    fn ignores_lines_without_complete_usage() {
        let claude = json!({"usage": {"input_tokens": 3, "cache_creation_input_tokens": 10,
            "cache_read_input_tokens": 8, "output_tokens": 4}});
        for key in claude["usage"].as_object().unwrap().keys() {
            let mut incomplete = claude.clone();
            incomplete["usage"].as_object_mut().unwrap().remove(key);
            assert!(usage(incomplete.to_string().as_bytes()).is_none(), "{key}");
        }
        for line in [
            "",
            "\n",
            "not json",
            r#"{"result":"Done"}"#,
            r#"{"usage":{"input_tokens":3,"output_tokens":4}}"#,
            r#"{"usage":[3,10,8,4]}"#,
            r#"[{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":8,"output_tokens":4}]"#,
            r#"{"usage":{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":-8,"output_tokens":4}}"#,
            r#"{"usage":{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":8,"output_tokens":4}} trailing"#,
        ] {
            assert!(usage(line.as_bytes()).is_none(), "{line:?}");
        }
    }

    #[test]
    fn invalid_claude_cost_leaves_counts_intact() {
        for cost in [json!(null), json!(-1), json!("unknown"), json!(0)] {
            let line = json!({"total_cost_usd":cost,"usage":{"input_tokens":3,
                "cache_creation_input_tokens":10,"cache_read_input_tokens":8,"output_tokens":4}});
            let Some(super::Meter::Claude(counts, price)) = usage(line.to_string().as_bytes())
            else {
                panic!("missing Claude usage for {line}");
            };
            assert_eq!(counts.input_tokens, 3);
            assert_eq!(price, (cost == 0).then_some(0.));
        }
    }

    #[test]
    fn claude_model_totals_must_fit_the_usage_record() {
        let model = json!({"inputTokens":1, "cacheReadInputTokens":0,
            "cacheCreationInputTokens":0, "outputTokens":1});
        let mut line = json!({"type":"result", "modelUsage":{"A":model, "B":model}});
        let input = |line: &serde_json::Value| {
            usage(line.to_string().as_bytes())
                .and_then(|meter| meter.api())
                .map(|counts| counts.input_tokens)
        };
        assert_eq!(input(&line), Some(2));
        line["usage"] = json!({"input_tokens":3, "cache_creation_input_tokens":10,
            "cache_read_input_tokens":8, "output_tokens":4});
        for (key, value) in [
            ("outputTokens", json!(-1)),
            ("outputTokens", json!(u64::MAX)),
            ("cacheReadInputTokens", json!(u64::MAX)),
        ] {
            let mut invalid = line.clone();
            invalid["modelUsage"]["B"][key] = value;
            assert_eq!(input(&invalid), Some(21), "{invalid}");
        }
    }

    #[test]
    fn claude_input_total_must_fit_the_usage_record() {
        for (input, created, read, expected) in [
            (0, 0, 0, Some(0)),
            (u64::MAX - 2, 1, 1, Some(u64::MAX)),
            (u64::MAX, 1, 0, None),
            (u64::MAX - 1, 1, 1, None),
        ] {
            let line = json!({"usage": {"input_tokens": input,
                "cache_creation_input_tokens": created, "cache_read_input_tokens": read,
                "output_tokens": 0}});
            assert_eq!(
                usage(line.to_string().as_bytes())
                    .and_then(|m| m.api())
                    .map(|u| u.input_tokens),
                expected
            );
        }
    }
}

pub const WAIT_HELP: &str = r#"On a work branch, wait for a fact. Ask for a decision. A wait pushes the branch without opening a pull request and frees the builder. The first wait costs no attempt. Each later wait spends an attempt. All waits count toward the loop’s hourly ceiling.
Set live or released to a release name, optionally with version, or set after to a UTC date and time. Give the next builder a note. Leave the other fields null.
Example .cm/result.json
{"summary":null,"ask":null,"adopt":null,"until":{"live":"app","released":null,"version":"1.2.3","after":null},"note":"Run the smoke test once the app is live."}"#;

/// The JSON Schema of the result a kind of card reports, in the form a strict structured
/// output takes (Codex's `--output-schema`): one object, every key required, a key that may
/// go unused typed with `null`. [`said`] also accepts omitted null keys for work and bug cards.
pub fn schema(kind: CardKind) -> serde_json::Value {
    let text = |what: &str| serde_json::json!({"type": ["string", "null"], "description": what});
    let (properties, required): (_, &[&str]) = match kind {
        CardKind::Work => (
            serde_json::json!({
                "summary": text("What changed and how it was tested, for the repository's readers: the commit message, and the pull request's title (its first line) and body. Never a cmrn: reference. Null with an ask or a wait."),
                "ask": text("A question only a person can answer. Null with a summary or a wait."),
                "until": {"type": ["object", "null"], "description": WAIT_HELP,
                    "additionalProperties": false, "required": ["live", "released", "version", "after"],
                    "properties": {
                        "live": text("Release to wait for in production."),
                        "released": text("Release to wait for on publication."),
                        "version": text("Optional version for live or released."),
                        "after": text("UTC timestamp, for example 2030-01-01T00:00:00Z."),
                    }},
                "note": text("With until, tell the next builder what to do when the wait ends. Otherwise null."),
                "adopt": {"type": ["array", "null"], "items": {"type": "string"},
                    "description": "Template, rule or skill files the submission makes the accepted revisions, each as <kind>/<id>=<path>. For direct claims only. Null when unused."},
            }),
            &["summary", "ask", "adopt", "until", "note"],
        ),
        CardKind::Bug => (
            serde_json::json!({
                "result": {"type": ["string", "null"], "enum": ["resume", "replace", "none", null]},
                "reason": text("With resume or replace, why, in one line: it is what the next reader of the card's history gets. Null with none or an ask."),
                "ask": text("A question only a person can answer, in place of a result. Null with a result."),
            }),
            &["result", "reason", "ask"],
        ),
        // The ship script judges a check card, and a worker's claim of one is given back before a
        // schema is written. The arm is here only to keep the match total.
        CardKind::Check => (serde_json::json!({}), &[]),
        CardKind::Preflight | CardKind::Review | CardKind::Ship => {
            let verdicts: &[&str] = if kind == CardKind::Ship {
                &["accept", "fix", "conflict"]
            } else {
                &["accept", "fix"]
            };
            (
                serde_json::json!({
                    "verdict": {"type": "string", "enum": verdicts},
                    "findings": {"type": "array", "items": {"type": "object", "additionalProperties": false,
                        "required": ["row", "text"], "properties": {"row": {"type": "string"}, "text": {"type": "string"}}}},
                    "blocked": text("If you could check nothing, explain why in place of a verdict (for example, your tools could not run or the subject's code would not open). Leave this null if you checked anything."),
                }),
                &["verdict", "findings", "blocked"],
            )
        }
    };
    serde_json::json!({"type": "object", "additionalProperties": false,
        "required": required, "properties": properties})
}

/// A work card's result: a summary with optional adoptions, an ask or a wait.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Worked {
    summary: Option<String>,
    ask: Option<String>,
    until: Option<WaitFor>,
    note: Option<String>,
    #[serde(default)]
    adopt: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Judged {
    pub(crate) verdict: VerdictWord,
    pub(crate) findings: Vec<FindingBody>,
    // Require the key even when null. Serde otherwise defaults a missing Option to None.
    #[serde(deserialize_with = "Option::deserialize")]
    pub(crate) blocked: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Word {
    Resume,
    Replace,
    None,
}

/// A bug card's result: exactly one of `result` and `ask`, and `reason` with a remedy.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Remedied {
    result: Option<Word>,
    reason: Option<String>,
    ask: Option<String>,
}

/// What step 7 reports.
pub enum Outcome {
    /// The result file could not be read.
    Missing(String),
    /// The file was read but did not match the required result.
    Invalid(String),
    Ask(String),
    Wait {
        until: WaitFor,
        note: String,
    },
    Submit {
        summary: String,
        adopt: Vec<String>,
    },
    Blocked(String),
    Verdict {
        verdict: VerdictWord,
        findings: Vec<FindingBody>,
    },
    /// A bug card's decision, or none for a lane's bug card.
    Result(Option<Decision>),
}

pub(crate) fn valid_wait(wait: &WaitFor, note: &str) -> bool {
    !note.trim().is_empty()
        && match (&wait.live, &wait.released, &wait.after, &wait.version) {
            (Some(name), None, None, version) | (None, Some(name), None, version) => {
                !name.trim().is_empty() && version.as_ref().is_none_or(|v| !v.trim().is_empty())
            }
            (None, None, Some(date), None) => !date.trim().is_empty(),
            _ => false,
        }
}

/// Step 6: `.cm/result.json` as this kind of card's schema has it. A file that is missing,
/// does not match, or gives anything other than one outcome, is no result.
pub fn said(dir: &Path, kind: CardKind, agent: &str, run: &Run) -> Outcome {
    let path = dir.join(RESULT);
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(e) => return Outcome::Missing(format!("the {agent} left no result in {RESULT}: {e}")),
    };
    let unmatched = |e: serde_json::Error| {
        Outcome::Invalid(format!(
            "{RESULT} does not match a {kind} card's result: {e}"
        ))
    };
    let neither =
        |pair: &str| Outcome::Invalid(format!("{RESULT} sets both of {pair}, or neither"));
    match kind {
        CardKind::Work => match crate::strict::from_slice(&text) {
            Ok(Worked {
                summary,
                ask,
                adopt,
                until,
                note,
            }) => match (summary, ask, until, note) {
                (Some(summary), None, None, None) => Outcome::Submit {
                    summary,
                    adopt: adopt.unwrap_or_default(),
                },
                (None, Some(ask), None, None)
                    if adopt.as_ref().is_none_or(|entries| entries.is_empty()) =>
                {
                    Outcome::Ask(ask)
                }
                (None, Some(_), None, None) => {
                    Outcome::Invalid(format!("{RESULT} sets adopt with an ask"))
                }
                (None, None, Some(until), Some(note))
                    if adopt.as_ref().is_none_or(|entries| entries.is_empty())
                        && valid_wait(&until, &note) =>
                {
                    Outcome::Wait { until, note }
                }
                (_, _, None, None) => neither("summary and ask"),
                _ => Outcome::Invalid(format!(
                    "{RESULT} needs one condition in until and a nonblank note. Use live or released with an optional version, or after alone. Leave summary, ask and adopt null."
                )),
            },
            Err(e) => unmatched(e),
        },
        CardKind::Bug => match crate::strict::from_slice(&text) {
            Ok(Remedied {
                result,
                reason,
                ask,
            }) => {
                let decided = |word: RemedyWord| match reason.as_deref().and_then(Reason::reported)
                {
                    Some(reason) => Outcome::Result(Some(Decision { word, reason })),
                    None => Outcome::Invalid(format!(
                        "{RESULT} has {word} and no reason: say why in one line under \"reason\""
                    )),
                };
                match (result, ask) {
                    (Some(Word::Resume), None) => decided(RemedyWord::Resume),
                    (Some(Word::Replace), None) => decided(RemedyWord::Replace),
                    // The API takes no reason with these, so one given is left out.
                    (Some(Word::None), None) => Outcome::Result(None),
                    (None, Some(ask)) => Outcome::Ask(ask),
                    _ => neither("result and ask"),
                }
            }
            Err(e) => unmatched(e),
        },
        // Unreachable in practice: the claim's intake gives a check claim back.
        CardKind::Check => {
            Outcome::Invalid("the ship script judges a check card, not an agent".to_owned())
        }
        CardKind::Preflight | CardKind::Review | CardKind::Ship => {
            match crate::strict::from_slice(&text) {
                Ok(Judged {
                    blocked: Some(why), ..
                }) => Outcome::Blocked(why),
                Ok(Judged {
                    verdict: VerdictWord::Accept | VerdictWord::Fix,
                    ..
                }) if let Some(reason) = &run.no_command => Outcome::Blocked(reason.clone()),
                Ok(Judged {
                    verdict,
                    findings,
                    blocked: None,
                }) => Outcome::Verdict { verdict, findings },
                Err(e) => unmatched(e),
            }
        }
    }
}
