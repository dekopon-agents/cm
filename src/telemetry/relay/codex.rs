//! Codex finishes children first. Index a whole export before following
//! parents. Only IDs, token counts and sampling durations cross batches.
//! Neither spans nor acknowledgements wait for another export.

use std::collections::HashMap;

use opentelemetry::trace::SpanContext;
use opentelemetry_proto::tonic::common::v1::KeyValue;
use opentelemetry_proto::tonic::trace::v1::{ScopeSpans, Span};
use prost::Message;
use tokio::sync::Mutex;

// In Codex 0.177.4 session_task.turn has turn totals but can be missing at
// shutdown. Sampling requests name the model, and dispatch events name the
// tool. Automatic compaction bypasses the sampling request span.
const REQUEST: &str = "try_run_sampling_request";

fn keep(span: &Span) -> bool {
    matches!(
        span.name.as_str(),
        "codex.exec" | "run_turn" | REQUEST | "run_auto_compact" | "dispatch_tool_call_with_state"
    )
}

pub(super) struct Filter {
    worker: Id,
    index: Mutex<Index>,
}

type Id = ([u8; 16], [u8; 8]);

fn id(span: &Span, bytes: &[u8]) -> Option<Id> {
    match (span.trace_id.as_slice().try_into(), bytes.try_into()) {
        (Ok(trace), Ok(span)) => Some((trace, span)),
        _ => None,
    }
}

enum Link {
    Kept,
    Dropped(Option<Id>),
}

#[derive(Default)]
struct Index {
    links: HashMap<Id, Link>,
    pending: HashMap<Id, Vec<KeyValue>>,
}

impl Index {
    fn record(&mut self, span: &Span) {
        let Some(key) = id(span, &span.span_id) else {
            return;
        };
        let parent = id(span, &span.parent_span_id);
        let link = if keep(span) {
            Link::Kept
        } else {
            Link::Dropped(parent)
        };
        self.links.insert(key, link);

        // Only the final handle_responses has usage. Its parent is
        // receiving_stream, a sibling of the timer under the model request.
        let Some(parent) = parent else { return };
        match span.name.as_str() {
            "handle_responses" => {
                let usage: Vec<_> = span
                    .attributes
                    .iter()
                    .filter(|a| {
                        a.key.starts_with("gen_ai.usage.") || a.key.starts_with("codex.usage.")
                    })
                    .cloned()
                    .collect();
                if !usage.is_empty() {
                    self.pending.insert(parent, usage);
                }
            }
            "codex.sampling" => {
                let duration = span
                    .end_time_unix_nano
                    .checked_sub(span.start_time_unix_nano);
                if let Some(duration) = duration
                    && let Ok(ns) = i64::try_from(duration)
                {
                    // The request can include time spent waiting for tools.
                    let duration = opentelemetry::KeyValue::new("codex.sampling.duration_ns", ns);
                    self.pending
                        .entry(parent)
                        .or_default()
                        .push((&duration).into());
                }
            }
            _ => {}
        }
    }

    fn ancestor(&self, previous: &HashMap<Id, Link>, span: &Span) -> Option<[u8; 8]> {
        // Bound the walk even for cyclic input.
        let mut next = id(span, &span.parent_span_id)?;
        for _ in 0..64 {
            match self.links.get(&next).or_else(|| previous.get(&next))? {
                Link::Kept => return (next.1 != span.span_id.as_slice()).then_some(next.1),
                Link::Dropped(parent) => next = (*parent)?,
            }
        }
        None
    }

    // A tool can keep a stream open across many exports. Bound unmatched
    // request data to one batch of encoded fields, even if a request never ends.
    fn bound_pending(&mut self) {
        let mut remaining = super::MAX_BATCH;
        self.pending.retain(|_, fields| {
            let bytes = fields.iter().map(Message::encoded_len).sum::<usize>();
            if bytes > remaining {
                return false;
            }
            remaining -= bytes;
            true
        });
    }
}

impl Filter {
    pub(super) fn new(worker: &SpanContext) -> Self {
        Self {
            worker: (worker.trace_id().to_bytes(), worker.span_id().to_bytes()),
            index: Mutex::default(),
        }
    }

    pub(super) async fn apply(&self, scopes: &mut Vec<ScopeSpans>) {
        let mut index = self.index.lock().await;
        let previous = std::mem::take(&mut index.links);
        for span in scopes.iter().flat_map(|scope| &scope.spans) {
            index.record(span);
        }
        for span in scopes.iter().flat_map(|scope| &scope.spans) {
            if span.name == "receiving_stream"
                && let Some(stream) = id(span, &span.span_id)
                && let Some(request) = id(span, &span.parent_span_id)
                && let Some(usage) = index.pending.remove(&stream)
            {
                index.pending.entry(request).or_default().extend(usage);
            }
        }
        scopes.retain_mut(|scope| {
            scope.spans.retain(keep);
            for span in &mut scope.spans {
                if span.name == REQUEST
                    && let Some(key) = id(span, &span.span_id)
                    && let Some(fields) = index.pending.remove(&key)
                {
                    span.attributes.extend(fields);
                }
                let parent = index.ancestor(&previous, span).unwrap_or(self.worker.1);
                span.trace_id.copy_from_slice(&self.worker.0);
                span.parent_span_id = parent.to_vec();
            }
            !scope.spans.is_empty()
        });
        index.bound_pending();
    }
}
