//! What `cm work` does with the worker's command, which it knows nothing about: runs it with
//! the packet, keeps the usage it printed, and reads the result it left in `.cm/`, as the
//! schema laid out beside the packet describes it.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::api::types::{CardKind, FindingBody, RemedyWord, Usage, VerdictWord};
use crate::error::Error;
use crate::worktree::{PACKET, RESULT};

/// How much of the lease is left when the command is killed: enough to report.
const LEFT: u64 = 10 * 60;

/// How long, once the command has ended, its output may take to drain: a process that left
/// the group holding its standard output, or a slow reader of cm's, does not hold the report
/// up.
const DRAIN: Duration = Duration::from_secs(10);

/// The longest output line read for usage. A usage line is short; an output line can be
/// megabytes, and is passed through without being kept.
const LINE: usize = 64 * 1024;

/// The leader of the command's process group: it waits for its standard input to close, then
/// kills the group, itself included. Only `cm work` holds that pipe's other end, so the group
/// dies when `cm work` closes it, at the cutoff or the command's end, or when the kernel does,
/// however `cm work` itself ends. It ignores the signals a terminal or a session sends, so
/// only the pipe ends it. No signal handler is needed, and none could answer SIGKILL.
const WATCH: &str = "trap '' HUP INT TERM; read -r x; kill -s KILL 0";

/// How the worker's command ended.
pub enum Ran {
    Exited(ExitStatus),
    /// Killed with ten minutes of the lease left.
    Cut,
}

/// Step 5: the command in a process group of its own in `dir`, with the packet on its standard
/// input and its standard output passed through. With ten minutes of the lease left (none on
/// a person's lane) the group is killed; once the command ends, whatever remains of the group
/// is killed too. Returns how it ended and step 6's usage: the last line it printed that is a
/// JSON object whose top-level `usage` holds the three counts, as `codex exec --json` ends.
/// None is no usage, never a guess.
pub fn ran(
    dir: &Path,
    command: &[String],
    lease_until: Option<u64>,
) -> Result<(Ran, Option<Usage>), Error> {
    let [program, args @ ..] = command else {
        return Err(Error::Input("no command to run".to_owned()));
    };
    let packet = dir.join(PACKET);
    let packet = std::fs::read(&packet).map_err(|e| Error::io(&packet, e))?;
    let failed = |command: &str, e: std::io::Error| Error::Tool {
        command: command.to_owned(),
        why: e.to_string(),
    };
    let mut watch = Command::new("/bin/sh")
        .args(["-c", WATCH])
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| failed("the process group's watcher", e))?;
    // The group lives while this is open: every way out of here closes it.
    let hold = watch.stdin.take();
    let group = i32::try_from(watch.id()).map_err(|e| Error::Input(e.to_string()))?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(dir)
        .process_group(group)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| failed(program, e))?;
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&packet);
        });
    }
    // Read and parsed apart from the passing on: a slow reader of cm's standard output holds up
    // the writer alone, so the usage is whatever the command printed, read as it printed it.
    let (said, heard) = std::sync::mpsc::channel();
    let (pass, passed) = std::sync::mpsc::channel::<Vec<u8>>();
    let (shown, written) = std::sync::mpsc::channel::<()>();
    // Standard output stays locked while chunks are waiting, so nothing cm says of its own
    // comes inside what was read; it is let go when none is, so an idle pipe holds nothing up.
    std::thread::spawn(move || {
        let _shown = shown;
        while let Ok(chunk) = passed.recv() {
            let (mut out, mut next) = (std::io::stdout().lock(), Some(chunk));
            while let Some(chunk) = next {
                let _ = out.write_all(&chunk).and_then(|()| out.flush());
                next = passed.try_recv().ok();
            }
        }
    });
    let out = child.stdout.take();
    std::thread::spawn(move || {
        let Some(mut out) = out else { return };
        let mut buffer = [0u8; 8192];
        let (mut line, mut long) = (Vec::new(), false);
        while let Ok(n @ 1..) = out.read(&mut buffer) {
            let _ = pass.send(buffer[..n].to_vec());
            for part in buffer[..n].split_inclusive(|b| *b == b'\n') {
                long = long || line.len() + part.len() > LINE;
                match long {
                    true => line.clear(),
                    false => line.extend_from_slice(part),
                }
                if part.ends_with(b"\n") {
                    if let Some(usage) = usage(&line) {
                        let _ = said.send(usage);
                    }
                    line.clear();
                    long = false;
                }
            }
        }
        if let Some(usage) = usage(&line) {
            let _ = said.send(usage);
        }
    });
    let waited = |e| failed(program, e);
    let ran = loop {
        if let Some(status) = child.try_wait().map_err(&waited)? {
            break Ran::Exited(status);
        }
        if lease_until.is_some_and(|end| crate::tokens::now() + LEFT >= end) {
            break Ran::Cut;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    drop(hold);
    let _ = watch.wait();
    if let Ran::Cut = ran {
        child.wait().map_err(&waited)?;
    }
    let (end, mut last) = (Instant::now() + DRAIN, None);
    let left = || end.saturating_duration_since(Instant::now());
    while let Ok(usage) = heard.recv_timeout(left()) {
        last = Some(usage);
    }
    // What was read is passed on before cm says anything of its own, within the same wait.
    let _ = written.recv_timeout(left());
    Ok((ran, last))
}

/// A line's usage, when it is a JSON object whose top-level `usage` holds the three counts.
fn usage(line: &[u8]) -> Option<Usage> {
    #[derive(Deserialize, Serialize)]
    struct Line {
        usage: Counts,
    }
    #[derive(Deserialize, Serialize)]
    struct Counts {
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
    }
    let Line { usage } = crate::strict::subset(line).ok()?;
    Some(Usage {
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        output_tokens: usage.output_tokens,
    })
}

/// The JSON Schema of the result a kind of card reports, in the form a strict structured
/// output takes (Codex's `--output-schema`): one object, every key required, a key that may
/// go unused typed with `null`. [`said`] reads exactly this, and the same object without its
/// null keys.
pub fn schema(kind: CardKind) -> serde_json::Value {
    let text = |what: &str| serde_json::json!({"type": ["string", "null"], "description": what});
    let (properties, required): (_, &[&str]) = match kind {
        CardKind::Work => (
            serde_json::json!({
                "summary": text("What changed and how it was tested, for the repository's readers: the commit message, and the pull request's title (its first line) and body. Never a cmrn: reference. Null with an ask."),
                "ask": text("A question only a person can answer, in place of a summary. Null with a summary."),
                "adopt": {"type": ["array", "null"], "items": {"type": "string"},
                    "description": "Template, rule or skill files the submission makes the accepted revisions, each as <kind>/<id>=<path>. For direct claims only. Null when unused."},
            }),
            &["summary", "ask", "adopt"],
        ),
        CardKind::Bug => (
            serde_json::json!({
                "result": {"type": ["string", "null"], "enum": ["resume", "replace", "none", null]},
                "ask": text("A question only a person can answer, in place of a result. Null with a result."),
            }),
            &["result", "ask"],
        ),
        CardKind::Preflight | CardKind::Review | CardKind::Ship => (
            serde_json::json!({
                "verdict": {"type": "string", "enum": ["accept", "fix"]},
                "findings": {"type": "array", "items": {"type": "object", "additionalProperties": false,
                    "required": ["row", "text"], "properties": {"row": {"type": "string"}, "text": {"type": "string"}}}},
            }),
            &["verdict", "findings"],
        ),
    };
    serde_json::json!({"type": "object", "additionalProperties": false,
        "required": required, "properties": properties})
}

/// A work card's result: a summary with optional adoptions, or an ask.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Worked {
    summary: Option<String>,
    ask: Option<String>,
    #[serde(default)]
    adopt: Option<Vec<String>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Judged {
    pub verdict: VerdictWord,
    pub findings: Vec<FindingBody>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Word {
    Resume,
    Replace,
    None,
}

/// A bug card's result: exactly one of the two.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Remedied {
    result: Option<Word>,
    ask: Option<String>,
}

/// What step 7 reports.
pub enum Outcome {
    /// Nothing the card's kind takes: the claim is given back with this note.
    Release(String),
    Ask(String),
    Submit {
        summary: String,
        adopt: Vec<String>,
    },
    Verdict(Judged),
    Result(Option<RemedyWord>),
}

/// Step 6: `.cm/result.json` as this kind of card's schema has it. A file that is missing,
/// does not match, or sets both of its pair or neither, is no result.
pub fn said(dir: &Path, kind: CardKind) -> Outcome {
    let path = dir.join(RESULT);
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(e) => return Outcome::Release(format!("the worker left no result in {RESULT}: {e}")),
    };
    let unmatched = |e: serde_json::Error| {
        Outcome::Release(format!(
            "{RESULT} does not match a {kind} card's result: {e}"
        ))
    };
    let neither =
        |pair: &str| Outcome::Release(format!("{RESULT} sets both of {pair}, or neither"));
    match kind {
        CardKind::Work => match crate::strict::from_slice(&text) {
            Ok(Worked {
                summary,
                ask,
                adopt,
            }) => match (summary, ask) {
                (Some(summary), None) => Outcome::Submit {
                    summary,
                    adopt: adopt.unwrap_or_default(),
                },
                (None, Some(ask)) if adopt.is_none_or(|entries| entries.is_empty()) => {
                    Outcome::Ask(ask)
                }
                (None, Some(_)) => Outcome::Release(format!("{RESULT} sets adopt with an ask")),
                _ => neither("summary and ask"),
            },
            Err(e) => unmatched(e),
        },
        CardKind::Bug => match crate::strict::from_slice(&text) {
            Ok(Remedied { result, ask }) => match (result, ask) {
                (Some(Word::Resume), None) => Outcome::Result(Some(RemedyWord::Resume)),
                (Some(Word::Replace), None) => Outcome::Result(Some(RemedyWord::Replace)),
                (Some(Word::None), None) => Outcome::Result(None),
                (None, Some(ask)) => Outcome::Ask(ask),
                _ => neither("result and ask"),
            },
            Err(e) => unmatched(e),
        },
        CardKind::Preflight | CardKind::Review | CardKind::Ship => {
            crate::strict::from_slice(&text).map_or_else(unmatched, Outcome::Verdict)
        }
    }
}
