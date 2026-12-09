//! What `cm work` does with the worker's command, which it knows nothing about: runs it with
//! the packet, and reads what it left in `.cm/`: the result, as the schema laid out beside
//! the packet describes it, and the usage the harness printed.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use serde::Deserialize;

use crate::api::types::{CardKind, FindingBody, RemedyWord, Usage, VerdictWord};
use crate::error::Error;
use crate::worktree::{OUTPUT, PACKET, RESULT};

/// How much of the lease is left when the command is killed: enough to report.
const LEFT: u64 = 10 * 60;

/// How long, once the command has ended, its output may take to drain: a process that left
/// the group holding its standard output does not hold the report up.
const DRAIN: Duration = Duration::from_secs(10);

/// How the worker's command ended.
pub enum Ran {
    Exited(ExitStatus),
    /// Killed with ten minutes of the lease left.
    Cut,
}

/// Step 5: the command in its own process group in `dir`, with the packet on its standard
/// input, its standard output passed through and copied to `.cm/output.jsonl`. With ten
/// minutes of the lease left (none on a person's lane) the group is killed; once the command
/// ends, whatever remains of the group is killed too.
pub fn ran(dir: &Path, command: &[String], lease_until: Option<u64>) -> Result<Ran, Error> {
    let [program, args @ ..] = command else {
        return Err(Error::Input("no command to run".to_owned()));
    };
    let packet = dir.join(PACKET);
    let packet = std::fs::read(&packet).map_err(|e| Error::io(&packet, e))?;
    let output = dir.join(OUTPUT);
    let mut copy = std::fs::File::create(&output).map_err(|e| Error::io(&output, e))?;
    let mut child = Command::new(program)
        .args(args)
        .current_dir(dir)
        .process_group(0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Tool {
            command: program.clone(),
            why: e.to_string(),
        })?;
    let group = child.id();
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&packet);
        });
    }
    let (drained, passed) = std::sync::mpsc::channel();
    if let Some(mut out) = child.stdout.take() {
        std::thread::spawn(move || {
            let (mut buffer, mut shown) = ([0u8; 8192], std::io::stdout());
            while let Ok(n @ 1..) = out.read(&mut buffer) {
                let _ = shown.write_all(&buffer[..n]).and_then(|()| shown.flush());
                let _ = copy.write_all(&buffer[..n]);
            }
            let _ = drained.send(());
        });
    }
    let waited = |e: std::io::Error| Error::Tool {
        command: program.clone(),
        why: e.to_string(),
    };
    let ran = loop {
        if let Some(status) = child.try_wait().map_err(waited)? {
            break Ran::Exited(status);
        }
        if lease_until.is_some_and(|end| crate::tokens::now() + LEFT >= end) {
            kill(group);
            child.wait().map_err(waited)?;
            break Ran::Cut;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    kill(group);
    let _ = passed.recv_timeout(DRAIN);
    Ok(ran)
}

/// Kills every process left in the group. One that is already empty is nothing to do.
fn kill(group: u32) {
    let _ = Command::new("kill")
        .args(["-s", "KILL", "--", &format!("-{group}")])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Step 6's usage: the last line of `.cm/output.jsonl` that is a JSON object whose top-level
/// `usage` holds the three counts, as `codex exec --json` ends. None is no usage, never a guess.
pub fn used(dir: &Path) -> Option<Usage> {
    #[derive(Deserialize)]
    struct Line {
        usage: Counts,
    }
    #[derive(Deserialize)]
    struct Counts {
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
    }
    let text = std::fs::read(dir.join(OUTPUT)).ok()?;
    let Line { usage } = text
        .split(|b| *b == b'\n')
        .rev()
        .find_map(|line| serde_json::from_slice::<Line>(line).ok())?;
    Some(Usage {
        input_tokens: usage.input_tokens,
        cached_input_tokens: usage.cached_input_tokens,
        output_tokens: usage.output_tokens,
    })
}

/// The JSON Schema of the result a kind of card reports. [`said`] reads exactly this.
pub fn schema(kind: CardKind) -> serde_json::Value {
    let summary = serde_json::json!({"type": "object", "additionalProperties": false,
        "required": ["summary"], "properties": {"summary": {"type": "string"},
            "adopt": {"type": "array", "items": {"type": "string"}}}});
    let ask = serde_json::json!({"type": "object", "additionalProperties": false,
        "required": ["ask"], "properties": {"ask": {"type": "string"}}});
    let verdict = serde_json::json!({"type": "object", "additionalProperties": false,
        "required": ["verdict", "findings"], "properties": {
            "verdict": {"enum": ["accept", "fix"]},
            "findings": {"type": "array", "items": {"type": "object", "additionalProperties": false,
                "required": ["row", "text"], "properties": {"row": {"type": "string"}, "text": {"type": "string"}}}}}});
    let result = serde_json::json!({"type": "object", "additionalProperties": false,
        "required": ["result"], "properties": {"result": {"enum": ["resume", "replace", "none"]}}});
    match kind {
        CardKind::Work => serde_json::json!({"oneOf": [summary, ask]}),
        CardKind::Preflight | CardKind::Review | CardKind::Ship => verdict,
        CardKind::Bug => serde_json::json!({"oneOf": [result, ask]}),
    }
}

/// A work card's result: what changed and how it was tested, and, on a lane that adopts, each
/// template, rule or skill file it makes the accepted one, as `<kind>/<id>=<path>`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub summary: String,
    #[serde(default)]
    pub adopt: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Asked {
    ask: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judged {
    pub verdict: VerdictWord,
    pub findings: Vec<FindingBody>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Word {
    Resume,
    Replace,
    None,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remedied {
    result: Word,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Said {
    Summary(Summary),
    Ask(Asked),
    Verdict(Judged),
    Result(Remedied),
}

/// What step 7 reports.
pub enum Outcome {
    /// Nothing the card's kind takes: the claim is given back with this note.
    Release(String),
    Ask(String),
    Submit(Summary),
    Verdict(Judged),
    Result(Option<RemedyWord>),
}

/// Step 6: `.cm/result.json` as this kind of card's schema has it. A file that is missing,
/// or does not match, is no result.
pub fn said(dir: &Path, kind: CardKind) -> Outcome {
    let path = dir.join(RESULT);
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(e) => return Outcome::Release(format!("the worker left no result in {RESULT}: {e}")),
    };
    let said = match serde_json::from_slice::<Said>(&text) {
        Ok(said) => said,
        Err(e) => return Outcome::Release(format!("{RESULT} matches no result's schema: {e}")),
    };
    match (kind, said) {
        (CardKind::Work, Said::Summary(summary)) => Outcome::Submit(summary),
        (CardKind::Work | CardKind::Bug, Said::Ask(asked)) => Outcome::Ask(asked.ask),
        (CardKind::Preflight | CardKind::Review | CardKind::Ship, Said::Verdict(judged)) => {
            Outcome::Verdict(judged)
        }
        (CardKind::Bug, Said::Result(Remedied { result })) => Outcome::Result(match result {
            Word::Resume => Some(RemedyWord::Resume),
            Word::Replace => Some(RemedyWord::Replace),
            Word::None => None,
        }),
        (kind, Said::Summary(_) | Said::Ask(_) | Said::Verdict(_) | Said::Result(_)) => {
            Outcome::Release(format!("{RESULT} is not a {kind} card's result"))
        }
    }
}
