//! What `cm work` does with the worker's command, which it knows nothing about: runs it with
//! the packet, keeps the usage it printed, and reads the result it left in `.cm/`, as the
//! schema laid out beside the packet describes it.

use std::io::{Read, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::Duration;

use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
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

/// The longest output line read for usage, including its newline if present. Longer lines
/// are passed through without being parsed.
const LINE: usize = 16 * 1024 * 1024;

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
/// input and, for standalone work, its output passed through. With ten minutes of the lease
/// left (none on a person's lane) the group is killed; once the command ends, what remains of the group
/// is killed too. Returns how it ended and step 6's usage: the last line it printed that is a
/// JSON object with usage counts from `codex exec --json` or `claude -p --output-format json`.
#[allow(
    clippy::disallowed_methods,
    reason = "spawn-supervised will move the harness launches"
)]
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
    tracing::debug!(command = ?log_command(program, args), "spawning harness");
    let log_only = crate::work::in_worker_log();
    let mut child = Command::new(program)
        .args(args)
        .current_dir(dir)
        .process_group(group)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(if log_only {
            Stdio::null()
        } else {
            Stdio::inherit()
        })
        .env_remove(crate::work::ACCOUNT_ENV)
        .spawn()
        .map_err(|e| failed(program, e))?;
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&packet);
        });
    }
    // Read and parsed apart from the passing on: a slow reader of cm's standard output holds up
    // the writer alone, so the usage is whatever the command printed, read as it printed it.
    let (said, heard) = tokio::sync::watch::channel(None);
    let (draining, drained) = std::sync::mpsc::channel::<()>();
    // Loop launch logs are diagnostics. The harness can echo anything it read.
    let pass = (!log_only).then(|| {
        let (pass, passed) = std::sync::mpsc::channel::<Vec<u8>>();
        let draining = draining.clone();
        // Keep each group of waiting chunks contiguous without locking stdout while idle.
        std::thread::spawn(move || {
            let _draining = draining;
            while let Ok(chunk) = passed.recv() {
                let (mut out, mut next) = (std::io::stdout().lock(), Some(chunk));
                while let Some(chunk) = next {
                    let _ = out.write_all(&chunk).and_then(|()| out.flush());
                    next = passed.try_recv().ok();
                }
            }
        });
        pass
    });
    let out = child.stdout.take();
    std::thread::spawn(move || {
        let _draining = draining;
        let Some(mut out) = out else { return };
        let keep_usage = |line: &[u8]| {
            if let Some(usage) = usage(line) {
                said.send_modify(|last| *last = Some(usage));
            }
        };
        let mut buffer = [0u8; 8192];
        let (mut line, mut long) = (Vec::new(), false);
        while let Ok(n @ 1..) = out.read(&mut buffer) {
            if let Some(pass) = &pass {
                let _ = pass.send(buffer[..n].to_vec());
            }
            for part in buffer[..n].split_inclusive(|b| *b == b'\n') {
                let needed = line.len() + part.len();
                long |= needed > LINE;
                if long {
                    line.clear();
                } else {
                    if needed > line.capacity() {
                        let capacity = needed.max(2 * line.capacity()).min(LINE);
                        line.reserve_exact(capacity - line.len());
                    }
                    line.extend_from_slice(part);
                }
                if part.ends_with(b"\n") {
                    keep_usage(&line);
                    line.clear();
                    long = false;
                }
            }
        }
        keep_usage(&line);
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
    // Usage is ready when the reader finishes. For standalone work, also wait for forwarding.
    let _ = drained.recv_timeout(DRAIN);
    let last = heard.borrow().clone();
    Ok((ran, last))
}

/// Harness commands are configurable, so every unrecognized argument might be a prompt
/// or a shell script. Keep only the known CLI spelling and redact opaque values.
fn log_command<'a>(program: &'a str, args: &'a [String]) -> Vec<&'a str> {
    const REDACTED: &str = "<redacted>";
    let name = Path::new(program)
        .file_name()
        .and_then(|name| name.to_str());
    let (switches, value_flags): (&[&str], &[&str]) = match name {
        Some("codex") => (
            &[
                "-",
                "--json",
                "--skip-git-repo-check",
                "--full-auto",
                "--ephemeral",
            ],
            &[
                "-m",
                "--model",
                "-c",
                "--config",
                "--sandbox",
                "--output-schema",
                "--color",
            ],
        ),
        Some("claude") => (
            &[
                "-p",
                "--print",
                "--verbose",
                "--dangerously-skip-permissions",
            ],
            &[
                "--model",
                "--effort",
                "--output-format",
                "--permission-mode",
                "--settings",
            ],
        ),
        _ => (&[], &[]),
    };
    let mut command = vec![program];
    let mut args = args.iter().map(String::as_str).peekable();
    if name == Some("codex") && args.next_if_eq(&"exec").is_some() {
        command.push("exec");
    }
    while let Some(arg) = args.next() {
        if switches.contains(&arg) {
            command.push(arg);
        } else if value_flags.contains(&arg) {
            command.push(arg);
            if args.next().is_some() {
                command.push(REDACTED);
            }
        } else {
            command.push(REDACTED);
        }
    }
    command
}

/// A line's usage, with Claude's uncached input and both cache counts added together.
fn usage(line: &[u8]) -> Option<Usage> {
    #[derive(Deserialize)]
    struct Line<T> {
        #[serde(
            deserialize_with = "object",
            bound(deserialize = "T: Deserialize<'de>")
        )]
        usage: T,
    }

    #[derive(Deserialize)]
    struct CodexCounts {
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
    }

    #[derive(Deserialize)]
    struct ClaudeCounts {
        input_tokens: u64,
        cache_creation_input_tokens: u64,
        cache_read_input_tokens: u64,
        output_tokens: u64,
    }

    fn counts<'de, T: Deserialize<'de>>(line: &'de str) -> serde_json::Result<T> {
        let mut json = serde_json::Deserializer::from_str(line);
        let Line { usage } = object(&mut json)?;
        json.end()?;
        Ok(usage)
    }

    let line = std::str::from_utf8(line).ok()?;
    if let Ok(usage) = counts::<CodexCounts>(line) {
        return Some(Usage {
            input_tokens: usage.input_tokens,
            cached_input_tokens: usage.cached_input_tokens,
            output_tokens: usage.output_tokens,
        });
    }
    let usage = counts::<ClaudeCounts>(line).ok()?;
    Some(Usage {
        input_tokens: usage
            .input_tokens
            .checked_add(usage.cache_creation_input_tokens)?
            .checked_add(usage.cache_read_input_tokens)?,
        cached_input_tokens: usage.cache_read_input_tokens,
        output_tokens: usage.output_tokens,
    })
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
    use super::usage;
    use serde_json::json;

    #[test]
    fn reads_only_complete_codex_and_claude_usage() {
        ignores_lines_without_complete_usage();
        let codex = br#"{"type":"turn.completed","usage":{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4,"reasoning_output_tokens":1}}"#;
        let claude = br#"{"type":"result","usage":{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":8,"output_tokens":4,"service_tier":"standard"},"result":"Done"}"#;
        for (harness, line) in [("codex", &codex[..]), ("claude", &claude[..])] {
            let counts = usage(line).unwrap_or_else(|| panic!("no usage for {harness}"));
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
                usage(line.to_string().as_bytes()).map(|u| u.input_tokens),
                expected
            );
        }
    }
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
