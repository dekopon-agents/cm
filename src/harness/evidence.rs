//! Keep only measured fields. Provider totals belong to the attempt once,
//! even when Claude attributes parts of the work to several model keys.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::shape::Unseen;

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

/// What the harness said it ran, for a run nobody chose a kit for.
#[derive(Default)]
pub(crate) struct Seen {
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) counted: Counted,
}

/// What the counts a harness printed cover.
#[derive(Clone, Copy, Default, PartialEq)]
pub(crate) enum Counted {
    #[default]
    Run,
    /// Codex printed its thread's total, and the thread has other turns than this run's.
    Thread,
}

impl Tokens {
    fn any(&self) -> bool {
        [
            self.input_tokens,
            self.cached_input_tokens,
            self.cache_write_input_tokens,
            self.output_tokens,
            self.reasoning_output_tokens,
        ]
        .into_iter()
        .flatten()
        .any(|n| n != 0)
    }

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
            reasoning_output_tokens: count(&["reasoning_output_tokens", "thinkingTokens"])
                .or_else(|| value["output_tokens_details"]["thinking_tokens"].as_u64()),
        }
    }
}

#[derive(Default, PartialEq)]
enum Observed {
    #[default]
    Unknown,
    One(String),
    Ambiguous,
}

impl Observed {
    fn see(&mut self, value: Option<&str>) {
        if let Some(value) = value {
            self.merge(if label(value) {
                Self::One(value.to_owned())
            } else {
                Self::Ambiguous
            });
        }
    }

    fn merge(&mut self, other: Self) {
        match (&*self, &other) {
            (_, Self::Unknown) => {}
            (Self::Unknown, _) => *self = other,
            (Self::One(a), Self::One(b)) if a == b => {}
            _ => *self = Self::Ambiguous,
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

// Provider-qualified Claude keys can include a namespace and a dated version.
fn model_key(key: &str) -> bool {
    let (name, version) = key
        .split_once('@')
        .map_or((key, None), |(name, version)| (name, Some(version)));
    key.len() <= 256
        && version.is_none_or(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
        && name
            .split('/')
            .all(|part| !matches!(part, "." | "..") && label(part))
}

#[derive(Default)]
pub(super) struct Events {
    // A final failure can omit usage or report zero after an earlier paid turn.
    pub(super) used_tokens: bool,
    early: Reading,
    first: Option<(Final, Reading)>,
}

#[derive(PartialEq)]
enum Final {
    Completed,
    Failed,
    Result(Option<bool>),
}

#[derive(Default, PartialEq)]
struct Reading {
    thread: Observed,
    turn: Observed,
    model: Observed,
    effort: Observed,
    usage: Option<Tokens>,
    total_cost_usd: Option<f64>,
    model_usage: BTreeMap<String, Tokens>,
}

impl Events {
    pub(super) fn read(&mut self, bytes: &[u8]) {
        #[derive(Deserialize)]
        struct Line {
            r#type: Option<String>,
            is_error: Option<bool>,
            thread_id: Option<String>,
            turn_id: Option<String>,
            model: Option<String>,
            effort: Option<String>,
            reasoning_effort: Option<String>,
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
        self.used_tokens |= event
            .usage
            .iter()
            .chain(event.models.iter().flat_map(|models| models.values()))
            .any(|value| Tokens::read(value).any());
        // Claude can report zero in a refusal after paid assistant replies.
        // Content blocks repeat reply usage, so use it only as evidence of work.
        if !self.used_tokens && event.r#type.as_deref() == Some("assistant") {
            #[derive(Deserialize)]
            struct Assistant {
                message: Message,
            }
            #[derive(Deserialize)]
            struct Message {
                usage: Value,
            }
            self.used_tokens = super::whole::<Assistant>(text)
                .is_ok_and(|reply| Tokens::read(&reply.message.usage).any());
        }
        let terminal = match event.r#type.as_deref() {
            Some("thread.started" | "turn.started") => None,
            Some("turn.completed") => Some(Final::Completed),
            Some("turn.failed") => Some(Final::Failed),
            Some("result") => Some(Final::Result(event.is_error)),
            None if event.usage.is_some() || event.models.is_some() => None,
            _ => return,
        };
        // Compare each final on its own. A repeat must never change the
        // observations that will be reconciled with the journal.
        let mut reading = Reading::default();
        let target = if terminal.is_some() {
            &mut reading
        } else if self.first.is_none() {
            &mut self.early
        } else {
            return;
        };
        target.thread.see(event.thread_id.as_deref());
        target.turn.see(event.turn_id.as_deref());
        target.model.see(event.model.as_deref());
        target.effort.see(event.effort.as_deref());
        target.effort.see(event.reasoning_effort.as_deref());
        if let Some(usage) = event.usage.filter(Value::is_object) {
            target.model.see(usage["model"].as_str());
            target.effort.see(usage["effort"].as_str());
            target.effort.see(usage["reasoning_effort"].as_str());
            target.usage = Some(Tokens::read(&usage));
        }
        if let Some(cost) = event.total_cost_usd {
            target.total_cost_usd = cost.as_f64().filter(|v| *v >= 0.);
        }
        if let Some(models) = event.models {
            for (key, usage) in models {
                if model_key(&key) {
                    target.model.merge(Observed::One(key.clone()));
                    target.model_usage.insert(key, Tokens::read(&usage));
                } else {
                    // A discarded key cannot turn a mixed run into a single-model run.
                    target.model = Observed::Ambiguous;
                }
            }
        }
        if let Some(kind) = terminal {
            let report = (kind, reading);
            match &self.first {
                Some(first) if first != &report => eprintln!(
                    "cm: conflicting harness final reports, keeping the first attempt reading"
                ),
                Some(_) => {}
                None => self.first = Some(report),
            }
        }
    }

    /// The evidence, what the harness said it ran, and the model calls the journal shows.
    pub(super) fn finish(self) -> (Evidence, Seen, Result<u64, Unseen>) {
        let printed = self.early.usage.is_some()
            || (self.first.as_ref()).is_some_and(|(_, reading)| reading.usage.is_some());
        let (evidence, model_calls) = self.reconciled();
        let seen = Seen {
            model: evidence.model.clone(),
            effort: evidence.effort.clone(),
            // Reconciling drops printed counts only for a resumed thread or an ambiguous turn.
            counted: if printed && evidence.usage.is_none() {
                Counted::Thread
            } else {
                Counted::Run
            },
        };
        (evidence, seen, model_calls)
    }

    fn reconciled(self) -> (Evidence, Result<u64, Unseen>) {
        let mut seen = self.early;
        if let Some((_, reading)) = self.first {
            seen.thread.merge(reading.thread);
            seen.turn.merge(reading.turn);
            seen.model.merge(reading.model);
            seen.effort.merge(reading.effort);
            seen.usage = reading.usage.or(seen.usage);
            seen.total_cost_usd = reading.total_cost_usd.or(seen.total_cost_usd);
            if !reading.model_usage.is_empty() {
                seen.model_usage = reading.model_usage;
            }
        }
        if matches!(seen.thread, Observed::Ambiguous) {
            return (Evidence::default(), Err(Unseen::Thread));
        }
        let thread_id = seen.thread.value();
        if matches!(seen.turn, Observed::Ambiguous) {
            let evidence = Evidence {
                thread_id,
                ..Evidence::default()
            };
            return (evidence, Err(Unseen::OtherTurn));
        }
        let mut calls = Err(Unseen::Thread);
        let mut turn_id = seen.turn.value();
        if let Some(thread) = &thread_id {
            calls = match journal(thread, turn_id.as_deref()) {
                Ok(Some(Context::Matched {
                    turn,
                    model,
                    effort,
                    resumed,
                    calls,
                })) => {
                    turn_id = Some(turn);
                    seen.model.merge(model);
                    seen.effort.merge(effort);
                    if resumed {
                        seen.usage = None;
                    }
                    match calls {
                        None => Err(Unseen::OtherTurn),
                        Some(0) => Err(Unseen::Totals),
                        Some(calls) => Ok(calls),
                    }
                }
                Ok(Some(Context::Ambiguous)) => {
                    let evidence = Evidence {
                        thread_id,
                        ..Evidence::default()
                    };
                    return (evidence, Err(Unseen::OtherTurn));
                }
                Ok(None) => Err(Unseen::Journal),
                Err(e) => {
                    eprintln!("cm: could not read harness attempt journal: {e}");
                    Err(Unseen::JournalUnread(e))
                }
            };
        }
        let evidence = Evidence {
            thread_id,
            turn_id,
            model: seen.model.value(),
            effort: seen.effort.value(),
            usage: seen.usage,
            total_cost_usd: seen.total_cost_usd,
            model_usage: seen.model_usage,
        };
        (evidence, calls)
    }
}

enum Context {
    Ambiguous,
    Matched {
        turn: String,
        model: Observed,
        effort: Observed,
        resumed: bool,
        /// The different running totals, unless other turns moved them too. Each model call moves
        /// the total once, and Codex can write the same one again.
        calls: Option<u64>,
    },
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
    let mut first = None;
    let mut multiple = false;
    let mut model = Observed::default();
    let mut effort = Observed::default();
    let mut totals = HashSet::new();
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
        if event["type"] == "event_msg" && payload["type"] == "token_count" {
            let total = &payload["info"]["total_token_usage"];
            if total.is_object() {
                totals.insert(total.clone());
            }
        }
        let id = match event["type"].as_str() {
            Some("session_meta") => {
                if payload["id"] != thread {
                    return Ok(None);
                }
                verified = true;
                continue;
            }
            Some("turn_context") => {
                let Some(id) = payload["turn_id"].as_str().filter(|id| label(id)) else {
                    return Ok(None);
                };
                if turn.is_none_or(|wanted| wanted == id) {
                    found = true;
                    for settings in [payload, &payload["collaboration_mode"]["settings"]] {
                        model.see(settings["model"].as_str());
                        for key in ["effort", "reasoning_effort", "model_reasoning_effort"] {
                            effort.see(settings[key].as_str());
                        }
                    }
                }
                id
            }
            Some("event_msg") => match payload["turn_id"].as_str() {
                Some(id) => id,
                None => continue,
            },
            _ => continue,
        };
        multiple |= first.get_or_insert_with(|| id.to_owned()) != id;
    }
    if !verified {
        return Ok(None);
    }
    // A thread total with an earlier turn has no known starting point.
    // Never use the last turn or the last token_count as a substitute.
    let Some(first) = first else {
        return Ok(None);
    };
    if turn.is_none() && multiple {
        return Ok(Some(Context::Ambiguous));
    }
    let resumed = turn.is_some_and(|id| id != first);
    if !found && !resumed {
        return Ok(None);
    }
    Ok(Some(Context::Matched {
        resumed,
        turn: turn.map_or(first, str::to_owned),
        model,
        effort,
        calls: (!multiple).then_some(totals.len() as u64),
    }))
}
