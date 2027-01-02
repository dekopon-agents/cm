//! Turns Claude's `--output-format stream-json --verbose` into spans under `cm.worker`, as it
//! arrives. Nothing here touches the worker's result: a line that does not read is passed over.

use std::collections::HashMap;
use std::time::SystemTime;

use serde::Deserialize;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::ClaudeCounts;
use super::transcript::SYNTHETIC;
use crate::spend::{Counts, Meter};
use crate::telemetry::{Failure, Launch, Span};

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    System {
        subtype: String,
        written_at: Option<At>,
    },
    Assistant {
        parent_tool_use_id: Option<String>,
        timestamp: At,
        message: Reply,
    },
    User {
        parent_tool_use_id: Option<String>,
        timestamp: At,
        message: Told,
    },
    #[serde(other)]
    Other,
}

/// Claude prints one line per content block. Those of one reply share its id and usage.
#[derive(Deserialize)]
struct Reply {
    id: String,
    model: String,
    usage: ClaudeCounts,
    content: Vec<Block>,
}

#[derive(Deserialize)]
pub(super) struct Told {
    pub(super) content: Content,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum Content {
    Blocks(Vec<Block>),
    Text(#[allow(dead_code, reason = "only the shape matters")] String),
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Block {
    ToolUse {
        id: String,
        name: String,
    },
    ToolResult {
        tool_use_id: String,
        is_error: Option<bool>,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(try_from = "String")]
pub(super) struct At(pub(super) SystemTime);

impl TryFrom<String> for At {
    type Error = time::error::Parse;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        OffsetDateTime::parse(&text, &Rfc3339).map(|at| Self(at.into()))
    }
}

/// Replies and calls the worker made itself, or one subagent made. They overlap with the others.
struct Thread {
    ended: SystemTime,
    reply: Option<Open>,
}

struct Open {
    id: String,
    model: String,
    usage: ClaudeCounts,
    began: SystemTime,
    ended: SystemTime,
}

struct Call {
    name: String,
    agent: Option<String>,
    began: SystemTime,
}

pub(super) struct Stream<'a> {
    worker: &'a Span,
    launch: Launch<'a>,
    /// By the id of the `Agent` call that started the subagent. None is the worker.
    threads: HashMap<Option<String>, Thread>,
    calls: HashMap<String, Call>,
    warned: bool,
}

impl<'a> Stream<'a> {
    pub(super) fn new(worker: &'a Span, launch: Launch<'a>) -> Self {
        Self {
            worker,
            launch,
            threads: HashMap::new(),
            calls: HashMap::new(),
            warned: false,
        }
    }

    pub(super) fn read(&mut self, line: &[u8]) {
        if line.trim_ascii().is_empty() {
            return;
        }
        match serde_json::from_slice(line) {
            Ok(Line::System {
                subtype,
                written_at: Some(at),
            }) if subtype == "init" => {
                self.thread(None, at);
            }
            Ok(Line::Assistant {
                parent_tool_use_id: agent,
                timestamp,
                message,
            }) => self.replied(agent, timestamp, message),
            Ok(Line::User {
                parent_tool_use_id: agent,
                timestamp,
                message,
            }) => {
                self.thread(agent, timestamp);
                if let Content::Blocks(blocks) = message.content {
                    for block in blocks {
                        if let Block::ToolResult {
                            tool_use_id: id,
                            is_error,
                        } = block
                            && let Some(call) = self.calls.remove(&id)
                        {
                            let span = self.called(&id, &call);
                            if is_error == Some(true) {
                                span.failed(Failure::Tool);
                            } else {
                                span.outcome("succeeded");
                            }
                            span.end_at(timestamp.0.max(call.began));
                        }
                    }
                }
            }
            Ok(Line::System { .. } | Line::Other) => {}
            Err(error) => {
                if !self.warned {
                    eprintln!(
                        "cm work: a line of Claude's output is left out of the trace, \
                         and so is any like it: {error}"
                    );
                }
                self.warned = true;
            }
        }
    }

    /// Moves the thread's end to `at`, never back, and returns it with its end until now.
    fn thread(&mut self, agent: Option<String>, at: At) -> (&mut Thread, SystemTime) {
        let thread = self.threads.entry(agent).or_insert(Thread {
            ended: at.0,
            reply: None,
        });
        let before = thread.ended;
        thread.ended = before.max(at.0);
        (thread, before)
    }

    fn replied(&mut self, agent: Option<String>, at: At, reply: Reply) {
        for block in reply.content {
            if let Block::ToolUse { id, name } = block {
                let agent = agent.clone();
                let began = at.0;
                self.calls.insert(id, Call { name, agent, began });
            }
        }
        if reply.model == SYNTHETIC {
            return;
        }
        let (thread, before) = self.thread(agent.clone(), at);
        let ended = thread.ended;
        // Claude runs a tool while the rest of the reply still arrives, so only another
        // reply ends this one.
        let last = match &mut thread.reply {
            Some(open) if open.id == reply.id => {
                open.ended = ended;
                return;
            }
            open => open.replace(Open {
                id: reply.id,
                model: reply.model,
                usage: reply.usage,
                began: before,
                ended,
            }),
        };
        if let Some(last) = last {
            self.reply(agent.as_deref(), last);
        }
    }

    /// Output tokens stay out: Claude prints a reply's usage as it stood when the reply began.
    fn reply(&self, agent: Option<&str>, reply: Open) {
        let span = self.span("cm.model_reply", agent, reply.began);
        span.text("gen_ai.response.model", &reply.model);
        let counts = Counts::from(reply.usage);
        let cache_write = counts.cache_write_input_tokens;
        if let Some(usage) = Meter::Claude(counts, None).api() {
            span.input(&usage, cache_write);
        }
        span.end_at(reply.ended);
    }

    fn called(&self, id: &str, call: &Call) -> Span {
        let span = self.span("cm.tool_call", call.agent.as_deref(), call.began);
        span.text("gen_ai.tool.name", &call.name);
        span.text("gen_ai.tool.call.id", id);
        span
    }

    fn span(&self, name: &'static str, agent: Option<&str>, began: SystemTime) -> Span {
        let span = self.worker.child(name, self.launch, began);
        if let Some(agent) = agent {
            span.text("cm.agent_call", agent);
        }
        span
    }

    /// The command has ended, so a call still open never got its result.
    pub(super) fn finish(mut self) {
        for (agent, thread) in std::mem::take(&mut self.threads) {
            if let Some(reply) = thread.reply {
                self.reply(agent.as_deref(), reply);
            }
        }
        for (id, call) in &self.calls {
            let span = self.called(id, call);
            span.outcome("no_result");
            span.end_at(SystemTime::now().max(call.began));
        }
    }
}
