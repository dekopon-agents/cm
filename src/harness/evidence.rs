//! Keep only measured fields. Provider totals belong to the attempt once,
//! even when Claude attributes parts of the work to several model keys.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Default, Deserialize, Serialize, PartialEq)]
pub(super) struct Evidence {
    thread_id: Option<String>,
    turn_id: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    usage: Option<Tokens>,
    total_cost_usd: Option<f64>,
    model_usage: BTreeMap<String, Tokens>,
}

#[derive(Default, Deserialize, Serialize, PartialEq)]
struct Tokens {
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    cache_write_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    reasoning_output_tokens: Option<u64>,
}

impl Tokens {
    fn read(value: &Value) -> Self {
        let count = |names: &[&str]| names.iter().find_map(|name| value[*name].as_u64());
        Self {
            input_tokens: count(&["input_tokens", "inputTokens"]),
            cached_input_tokens: count(&[
                "cached_input_tokens",
                "cache_read_input_tokens",
                "cacheReadInputTokens",
            ]),
            cache_write_input_tokens: count(&[
                "cache_write_input_tokens",
                "cache_creation_input_tokens",
                "cacheCreationInputTokens",
            ]),
            output_tokens: count(&["output_tokens", "outputTokens"]),
            reasoning_output_tokens: count(&["reasoning_output_tokens", "thinkingTokens"]),
        }
    }
}

#[derive(Default)]
enum Observed {
    #[default]
    Unknown,
    One(String),
    Ambiguous,
}

impl Observed {
    fn see(&mut self, value: Option<&str>) {
        if let Some(value) = value.filter(|s| label(s)) {
            match self {
                Self::Unknown => *self = Self::One(value.to_owned()),
                Self::One(old) if old != value => *self = Self::Ambiguous,
                _ => {}
            }
        }
    }

    fn value(self) -> Option<String> {
        match self {
            Self::One(s) => Some(s),
            _ => None,
        }
    }
}

// No free-form provider strings, argument lists, messages or paths.
fn label(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 256
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-:[]+".contains(&b))
}

#[derive(Default)]
pub(super) struct Events {
    thread: Observed,
    turn: Observed,
    model: Observed,
    effort: Observed,
    report: Report,
}

#[derive(Default)]
enum Report {
    #[default]
    Missing,
    Partial(Evidence),
    Final(Evidence),
}

impl Events {
    pub(super) fn read(&mut self, bytes: &[u8]) {
        #[derive(Deserialize)]
        struct Line {
            r#type: Option<String>,
            thread_id: Option<String>,
            turn_id: Option<String>,
            model: Option<String>,
            #[serde(alias = "reasoning_effort")]
            effort: Option<String>,
            usage: Option<Value>,
            total_cost_usd: Option<Value>,
            #[serde(rename = "modelUsage")]
            models: Option<BTreeMap<String, Value>>,
        }
        let Ok(text) = std::str::from_utf8(bytes) else {
            return;
        };
        let Ok(event) = super::whole::<Line>(text) else {
            return;
        };
        let terminal = match event.r#type.as_deref() {
            Some("thread.started") => {
                self.thread.see(event.thread_id.as_deref());
                return;
            }
            Some("turn.started") => {
                self.turn.see(event.turn_id.as_deref());
                self.thread.see(event.thread_id.as_deref());
                self.model.see(event.model.as_deref());
                self.effort.see(event.effort.as_deref());
                return;
            }
            Some("turn.completed" | "turn.failed" | "result") => true,
            None if event.usage.is_some() || event.models.is_some() => false,
            _ => return,
        };
        let usage = event.usage.filter(Value::is_object);
        let field = |key: &str| usage.as_ref()?[key].as_str().map(str::to_owned);
        let reading = Evidence {
            thread_id: event.thread_id.filter(|s| label(s)),
            turn_id: event.turn_id.filter(|s| label(s)),
            model: event.model.or_else(|| field("model")).filter(|s| label(s)),
            effort: event
                .effort
                .or_else(|| field("effort"))
                .or_else(|| field("reasoning_effort"))
                .filter(|s| label(s)),
            usage: usage.as_ref().map(Tokens::read),
            total_cost_usd: event
                .total_cost_usd
                .and_then(|v| v.as_f64())
                .filter(|v| *v >= 0.),
            model_usage: event
                .models
                .unwrap_or_default()
                .into_iter()
                .filter(|(key, _)| label(key))
                .map(|(key, usage)| (key, Tokens::read(&usage)))
                .collect(),
        };
        if let Report::Final(first) = &self.report {
            if terminal && first != &reading {
                eprintln!(
                    "cm: conflicting harness final reports, keeping the first attempt reading"
                );
            }
            return;
        }
        self.report = if terminal {
            Report::Final(reading)
        } else {
            Report::Partial(reading)
        };
    }

    pub(super) fn finish(mut self) -> Evidence {
        let mut evidence = match self.report {
            Report::Missing => Evidence::default(),
            Report::Partial(reading) | Report::Final(reading) => reading,
        };
        self.thread.see(evidence.thread_id.as_deref());
        self.turn.see(evidence.turn_id.take().as_deref());
        self.model.see(evidence.model.as_deref());
        self.effort.see(evidence.effort.as_deref());
        for key in evidence.model_usage.keys() {
            self.model.see(Some(key));
        }
        evidence.thread_id = self.thread.value();
        if !matches!(self.turn, Observed::Ambiguous) {
            evidence.turn_id = self.turn.value();
            if let Some(thread) = &evidence.thread_id {
                match journal(thread, evidence.turn_id.as_deref()) {
                    Ok(Some(context)) => {
                        evidence.turn_id = Some(context.turn);
                        self.model.see(context.model.as_deref());
                        self.effort.see(context.effort.as_deref());
                    }
                    Ok(None) => {}
                    Err(e) => eprintln!("cm: could not read harness attempt journal: {e}"),
                }
            }
        }
        evidence.model = self.model.value();
        evidence.effort = self.effort.value();
        evidence
    }
}

struct Context {
    turn: String,
    model: Option<String>,
    effort: Option<String>,
}

// Only inspect the named thread's rollout. Never choose by recency or checkout.
fn journal(thread: &str, turn: Option<&str>) -> io::Result<Option<Context>> {
    let Some(home) = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".codex")))
    else {
        return Ok(None);
    };
    let mut matches = Vec::new();
    let sessions = home.join("sessions");
    if !sessions.try_exists()? {
        return Ok(None);
    }
    find(&sessions, thread, 3, &mut matches)?;
    let [path] = matches.as_slice() else {
        return Ok(None);
    };
    context(BufReader::new(File::open(path)?), thread, turn)
}

fn find(dir: &Path, thread: &str, depth: usize, matches: &mut Vec<PathBuf>) -> io::Result<()> {
    let suffix = format!("-{thread}.jsonl");
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if kind.is_dir() && depth > 0 && name.bytes().all(|b| b.is_ascii_digit()) {
            find(&entry.path(), thread, depth - 1, matches)?;
        } else if kind.is_file()
            && ((name.starts_with("rollout-") && name.ends_with(&suffix))
                || name.strip_suffix(".jsonl") == Some(thread))
        {
            matches.push(entry.path());
        }
    }
    Ok(())
}

fn context(
    mut input: impl BufRead,
    thread: &str,
    turn: Option<&str>,
) -> io::Result<Option<Context>> {
    let mut turns = BTreeSet::new();
    let mut model = Observed::default();
    let mut effort = Observed::default();
    let mut found = false;
    let mut verified = false;
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        if input
            .by_ref()
            .take(super::LINE as u64 + 1)
            .read_until(b'\n', &mut bytes)?
            == 0
        {
            break;
        }
        if bytes.len() > super::LINE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized journal line",
            ));
        }
        let event: Value = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        let payload = &event["payload"];
        match event["type"].as_str() {
            Some("session_meta") => {
                if payload["id"] != thread {
                    return Ok(None);
                }
                verified = true;
            }
            Some("turn_context") => {
                let Some(id) = payload["turn_id"].as_str().filter(|id| label(id)) else {
                    return Ok(None);
                };
                turns.insert(id.to_owned());
                if turn.is_none_or(|wanted| wanted == id) {
                    found = true;
                    for settings in [payload, &payload["collaboration_mode"]["settings"]] {
                        model.see(settings["model"].as_str());
                        for key in ["effort", "reasoning_effort", "model_reasoning_effort"] {
                            effort.see(settings[key].as_str());
                        }
                    }
                }
            }
            Some("event_msg") => {
                if let Some(id) = payload["turn_id"].as_str() {
                    turns.insert(id.to_owned());
                }
                // token_count totals may include an earlier session. Without
                // a baseline they say nothing about this attempt's usage.
            }
            _ => {}
        }
    }
    if !verified || !found || (turn.is_none() && turns.len() != 1) {
        return Ok(None);
    }
    Ok(turn
        .map(str::to_owned)
        .or_else(|| turns.pop_first())
        .map(|turn| Context {
            turn,
            model: model.value(),
            effort: effort.value(),
        }))
}
