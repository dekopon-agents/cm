use std::process::Command;

use serde_json::Value;

use super::{Request, StandIn};

pub fn isolate(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"OTEL_") {
            command.env_remove(key);
        }
    }
    for key in [
        "CLAUDE_CODE_SESSION_ID",
        "CODEX_THREAD_ID",
        "TRACEPARENT",
        "TRACESTATE",
        "CM_TRACE_ACCOUNT",
        "ENABLE_BETA_TRACING_DETAILED",
        "CLAUDE_CODE_ENABLE_TELEMETRY",
        "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA",
    ] {
        command.env_remove(key);
    }
}

pub fn collector() -> StandIn {
    StandIn::start(|_, _| (200, "{}"))
}

pub fn spans(collector: &StandIn, path: &str, sentinel: &str) -> Vec<Value> {
    let mut spans = Vec::new();
    for request in collector.requests() {
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, path);
        assert!(
            request
                .header("content-type")
                .unwrap()
                .starts_with("application/json")
        );
        assert!(
            !std::str::from_utf8(&request.body)
                .unwrap()
                .contains(sentinel)
        );
        for resource in request.json()["resourceSpans"].as_array().unwrap() {
            assert!(!resource["resource"]["attributes"].is_null());
            for scope in resource["scopeSpans"].as_array().unwrap() {
                spans.extend(scope["spans"].as_array().unwrap().iter().cloned());
            }
        }
    }
    spans
}

pub fn named<'a>(spans: &'a [Value], name: &str) -> &'a Value {
    let mut matches = spans.iter().filter(|span| span["name"] == name);
    let span = matches
        .next()
        .unwrap_or_else(|| panic!("no {name} in {spans:#?}"));
    assert!(matches.next().is_none(), "multiple spans named {name}");
    span
}

pub fn attribute<'a>(span: &'a Value, key: &str) -> &'a Value {
    let mut found = span["attributes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|attr| attr["key"] == key);
    let value = found.next().map_or(&Value::Null, |attr| &attr["value"]);
    assert!(found.next().is_none(), "duplicate {key} in {span:#?}");
    value
}

/// The request carries exactly this exported span, and its tracestate if it has one.
pub fn sent_in(request: &Request, span: &Value) {
    let id = |key: &str| span[key].as_str().unwrap();
    assert_eq!(
        request.header("traceparent").map(str::to_owned),
        Some(format!("00-{}-{}-01", id("traceId"), id("spanId"))),
        "{} {}",
        request.method,
        request.path
    );
    let state = span["traceState"]
        .as_str()
        .filter(|state| !state.is_empty());
    assert_eq!(request.header("tracestate"), state, "{}", request.path);
}

pub fn untraced(request: &Request) {
    for name in ["traceparent", "tracestate"] {
        assert!(request.header(name).is_none(), "{name} on {}", request.path);
    }
}

pub fn child_of(child: &Value, parent: &Value) {
    assert_eq!(child["traceId"], parent["traceId"]);
    assert_eq!(child["parentSpanId"], parent["spanId"]);
    assert_ne!(child["spanId"], parent["spanId"]);
}
