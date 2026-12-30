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

pub const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

pub fn inherit(command: &mut Command, otlp: Option<&StandIn>) {
    command.env("TRACEPARENT", TRACEPARENT);
    if let Some(otlp) = otlp {
        command
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json");
    }
}

/// Requests on a task that inherits the command's context, with and without export.
pub fn check_inherited(requests: &[Request], otlp: Option<&StandIn>) {
    let all = otlp.map(|o| spans(o, "/v1/traces", "private-"));
    assert!(!requests.is_empty());
    for request in requests {
        if let Some(all) = &all {
            let call = api_span(request, all);
            assert_eq!(call["traceId"], &TRACEPARENT[3..35]);
            assert_eq!(call["parentSpanId"], &TRACEPARENT[36..52]);
        } else {
            assert_eq!(
                request.header("traceparent"),
                Some(TRACEPARENT),
                "{}",
                request.path
            );
        }
    }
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

/// The exported API attempt named by the request, including its trace state.
pub fn api_span<'a>(request: &Request, all: &'a [Value]) -> &'a Value {
    let parent = request.header("traceparent").expect(&request.path);
    let span = all
        .iter()
        .find(|span| {
            span["name"] == "cm.api"
                && parent
                    == format!(
                        "00-{}-{}-01",
                        span["traceId"].as_str().unwrap(),
                        span["spanId"].as_str().unwrap()
                    )
        })
        .unwrap_or_else(|| {
            panic!(
                "no cm.api for {} {} ({parent})",
                request.method, request.path
            )
        });
    assert_eq!(
        attribute(span, "http.request.method")["stringValue"],
        request.method
    );
    let state = span["traceState"]
        .as_str()
        .filter(|state| !state.is_empty());
    assert_eq!(request.header("tracestate"), state, "{}", request.path);
    span
}

pub fn sent_in(request: &Request, all: &[Value], parent: &Value) {
    child_of(api_span(request, all), parent);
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
