use super::*;
use common::telemetry::{attribute, child_of, collector, named, spans};

const PACKET: &str = "private packet sentinel used only on stdin";
const TRACE_PATH: &str = "/worker-traces";
const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

/// The two stand-in harnesses export an interaction using the context and metadata they
/// received. Codex writes its attributes on the span, while Claude writes them on the resource.
const WORKER: &str = r#"#!/usr/bin/env python3
import json, os, signal, sys, tomllib, urllib.parse, urllib.request
from pathlib import Path

packet = sys.stdin.read()
Path("packet-seen").write_text(packet)
Path("args.json").write_text(json.dumps(sys.argv[1:]))
values = {key: os.environ.get(key) for key in (
    "TRACEPARENT", "TRACESTATE", "OTEL_RESOURCE_ATTRIBUTES",
    "OTEL_EXPORTER_OTLP_ENDPOINT", "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS", "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
    "OTEL_TRACES_EXPORTER", "OTEL_METRICS_EXPORTER", "OTEL_LOGS_EXPORTER",
    "OTEL_LOG_USER_PROMPTS", "OTEL_LOG_TOOL_CONTENT", "OTEL_LOG_TOOL_DETAILS",
    "OTEL_LOG_RAW_API_BODIES", "CLAUDE_CODE_ENABLE_TELEMETRY",
    "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA",
)}
Path("trace-env.json").write_text(json.dumps(values))

if values["TRACEPARENT"]:
    _, trace_id, parent, _ = values["TRACEPARENT"].split("-")
    attrs = dict(item.split("=", 1) for item in values["OTEL_RESOURCE_ATTRIBUTES"].split(","))
    attrs["service.name"] = "stand-in-worker"
    resource = {"attributes": [
        {"key": key, "value": {"stringValue": urllib.parse.unquote(value)}}
        for key, value in attrs.items()
    ]}
    span = {"name": "worker.interaction", "traceId": trace_id, "parentSpanId": parent,
            "spanId": os.urandom(8).hex(), "traceState": values["TRACESTATE"]}
    target = values["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"]
    if values["CLAUDE_CODE_ENHANCED_TELEMETRY_BETA"] != "1":
        config = tomllib.loads("\n".join(sys.argv[4::2]))["otel"]
        assert config["exporter"] == config["metrics_exporter"] == "none"
        assert config["log_user_prompt"] is False
        target = config["trace_exporter"]["otlp-http"]["endpoint"]
        assert config["trace_exporter"]["otlp-http"]["protocol"] == "json"
        span["attributes"] = [{"key": key, "value": {"stringValue": value}}
                              for key, value in config["span_attributes"].items()]
    body = {"resourceSpans": [{"resource": resource, "scopeSpans": [{"spans": [span]}]}]}
    headers = {"Content-Type": "application/json"}
    if values["CLAUDE_CODE_ENHANCED_TELEMETRY_BETA"] == "1":
        header, value = values["OTEL_EXPORTER_OTLP_TRACES_HEADERS"].split("=", 1)
        headers[header] = value
    request = urllib.request.Request(target, json.dumps(body).encode(), headers)
    with urllib.request.urlopen(request, timeout=3) as response:
        assert response.status == 200

if "crash" in packet:
    os.kill(os.getpid(), signal.SIGKILL)
print('{"usage":{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4}}')
Path(".cm/result.json").write_text(json.dumps({"ask": packet}))
"#;

fn fixture(rig: &Rig) {
    common::executable(&rig.path("bin/harness"), WORKER);
}

fn json_file(tree: &Path, name: &str) -> Value {
    serde_json::from_slice(&fs::read(tree.join(name)).unwrap()).unwrap()
}

fn with_collector(command: &mut Command, otlp: &StandIn) -> String {
    let endpoint = format!("{}{TRACE_PATH}", otlp.url);
    command
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &endpoint)
        .env("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-otel-test=fixture")
        .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/json")
        .env(
            "OTEL_RESOURCE_ATTRIBUTES",
            "deployment.environment.name=test,cm.card=old",
        )
        .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
        .env("OTEL_LOG_USER_PROMPTS", "1")
        .env("OTEL_LOG_TOOL_CONTENT", "1")
        .env("OTEL_LOG_TOOL_DETAILS", "1")
        .env("OTEL_LOG_RAW_API_BODIES", "1")
        .env("OTEL_LOGS_EXPORTER", "otlp")
        .env("OTEL_METRICS_EXPORTER", "otlp");
    endpoint
}

fn worker_tree(rig: &Rig, lane: &str, launch: &str) -> PathBuf {
    rig.path(&format!("trees/{lane}/{launch}"))
}

#[test]
fn loop_workers_join_the_pass_trace_with_redacted_telemetry() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("review", "claude-print", "model-b", "low"),
    ]);
    create(&rig.path("home/.claude-blue%team"));
    rig.settings(
        &[
            default_harnesses(),
            rig.lane_settings("build", ""),
            rig.lane_settings("review", r#"profile = "blue%team""#),
        ]
        .concat(),
    );
    fixture(&rig);
    let api = rig.basic(vec![
        lane("build", &["work-1"], 1, 0),
        lane("review", &["work-2"], 1, 0),
    ]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut claim = claimed(req, &api.base);
            claim["packet"] = json!(PACKET);
            (200, claim.to_string())
        } else {
            api.answer(req)
        }
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    let endpoint = with_collector(&mut command, &otlp);
    command
        .env("TRACEPARENT", TRACEPARENT)
        .env("TRACESTATE", "fixture=parent");
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 2);
    runner.stop();
    let all = until(|| {
        let spans = spans(&otlp, TRACE_PATH, PACKET);
        (spans.len() >= 9).then_some(spans)
    });
    assert_eq!(all.len(), 9, "{all:#?}");
    let pass = named(&all, "cm.pass");
    assert_eq!(pass["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736");
    assert_eq!(pass["parentSpanId"], "00f067aa0ba902b7");
    for (lane, card, account) in [
        ("build", "work-1", "codex"),
        ("review", "work-2", "claude:blue%team"),
    ] {
        let claim = requests(&api, &format!("/{lane}/claims"))[0].json();
        let launch = claim["launch"].as_str().unwrap();
        let mine: Vec<_> = all
            .iter()
            .filter(|span| {
                span["name"].as_str().unwrap().starts_with("cm.")
                    && attribute(span, "cm.launch_id")["stringValue"] == launch
            })
            .cloned()
            .collect();
        assert_eq!(mine.len(), 3, "{mine:#?}");
        let start = named(&mine, "cm.start");
        let work = named(&mine, "cm.worker");
        child_of(start, pass);
        child_of(named(&mine, "cm.claim"), start);
        child_of(work, start);
        let interaction = all
            .iter()
            .find(|span| {
                span["name"] == "worker.interaction" && span["parentSpanId"] == work["spanId"]
            })
            .unwrap();
        child_of(interaction, work);
        assert_eq!(interaction["traceState"], "fixture=parent");
        for span in &mine {
            for (key, value) in [
                ("cm.card", card),
                ("cm.lane", lane),
                ("cm.account", account),
            ] {
                assert_eq!(attribute(span, key)["stringValue"], value, "{span:#?}");
            }
        }
        for (key, count) in [
            ("gen_ai.usage.input_tokens", "21"),
            ("gen_ai.usage.cache_read.input_tokens", "8"),
            ("gen_ai.usage.output_tokens", "4"),
        ] {
            assert_eq!(attribute(work, key)["intValue"], count);
        }
        let tree = worker_tree(&rig, lane, launch);
        assert_eq!(
            fs::read_to_string(tree.join("packet-seen")).unwrap(),
            PACKET
        );
        let env = json_file(&tree, "trace-env.json");
        assert_eq!(env["TRACESTATE"], "fixture=parent");
        assert_eq!(env["OTEL_EXPORTER_OTLP_ENDPOINT"], otlp.url);
        assert_eq!(env["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"], endpoint);
        assert_eq!(
            env["OTEL_EXPORTER_OTLP_TRACES_HEADERS"],
            "x-otel-test=fixture"
        );
        assert_eq!(env["OTEL_EXPORTER_OTLP_TRACES_PROTOCOL"], "http/json");
        assert_eq!(env["OTEL_TRACES_EXPORTER"], "otlp");
        assert_eq!(env["OTEL_METRICS_EXPORTER"], "none");
        assert_eq!(env["OTEL_LOGS_EXPORTER"], "none");
        for key in [
            "OTEL_LOG_USER_PROMPTS",
            "OTEL_LOG_TOOL_CONTENT",
            "OTEL_LOG_TOOL_DETAILS",
            "OTEL_LOG_RAW_API_BODIES",
        ] {
            assert_eq!(env[key], "0", "{key}");
        }
        let resource = otlp
            .requests()
            .iter()
            .find_map(|request| {
                let body = request.json();
                body["resourceSpans"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|resource| {
                        resource["scopeSpans"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|scope| scope["spans"].as_array().unwrap().contains(interaction))
                            .then(|| resource["resource"].clone())
                    })
            })
            .unwrap();
        for (key, value) in [
            ("cm.launch_id", launch),
            ("cm.card", card),
            ("cm.lane", lane),
            ("cm.account", account),
            ("deployment.environment.name", "test"),
        ] {
            assert_eq!(
                attribute(&resource, key)["stringValue"],
                value,
                "{resource:#?}"
            );
        }
        let args: Vec<String> = serde_json::from_value(json_file(&tree, "args.json")).unwrap();
        if account == "codex" {
            let (pairs, rest) = args[2..].as_chunks::<2>();
            assert!(rest.is_empty());
            let options = pairs
                .iter()
                .map(|[flag, value]| {
                    assert_eq!(flag, "-c");
                    value.as_str()
                })
                .collect::<Vec<_>>()
                .join("\n");
            let config: toml::Table = toml::from_str(&options).unwrap();
            assert_eq!(
                config["otel"]["trace_exporter"]["otlp-http"]["endpoint"].as_str(),
                Some(endpoint.as_str())
            );
            assert_eq!(
                config["otel"]["trace_exporter"]["otlp-http"]["protocol"].as_str(),
                Some("json")
            );
            let attrs = &config["otel"]["span_attributes"];
            for (key, value) in [
                ("cm.launch_id", launch),
                ("cm.card", card),
                ("cm.lane", lane),
                ("cm.account", account),
            ] {
                assert_eq!(attrs[key].as_str(), Some(value));
            }
            assert_eq!(config["otel"]["exporter"].as_str(), Some("none"));
            assert_eq!(config["otel"]["metrics_exporter"].as_str(), Some("none"));
            assert_eq!(config["otel"]["log_user_prompt"].as_bool(), Some(false));
        } else {
            assert_eq!(args, ["model-b", "low"]);
            assert_eq!(env["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
            assert_eq!(env["CLAUDE_CODE_ENHANCED_TELEMETRY_BETA"], "1");
        }
    }
    for request in otlp.requests() {
        let codex = request.json()["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap()
            .iter()
            .any(|span| {
                span["name"] == "worker.interaction"
                    && attribute(span, "cm.account")["stringValue"] == "codex"
            });
        assert_eq!(request.header("x-otel-test"), (!codex).then_some("fixture"));
    }
}

#[test]
fn interrupt_flushes_the_pass_and_a_refused_start() {
    let rig = Rig::new();
    let otlp = collector();
    let (api, out) = interrupt_pending_start_with(
        &rig,
        StartReply::Refused,
        |api| {
            let mut command = rig.cmd(api);
            with_collector(&mut command, &otlp);
            command
        },
        || {},
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(requests(&api, "/claims").is_empty());
    let collected = spans(&otlp, TRACE_PATH, "final refusal");
    assert_eq!(collected.len(), 2, "{collected:#?}");
    let pass = named(&collected, "cm.pass");
    assert_eq!(attribute(pass, "cm.outcome")["stringValue"], "interrupted");
    let start = named(&collected, "cm.start");
    child_of(start, pass);
    assert_eq!(start["status"]["code"], 2);
}

#[test]
fn loop_worker_trace_records_a_crash_and_a_fresh_start_on_retry() {
    let rig = Rig::new();
    fixture(&rig);
    let mut prior = None;
    for crash in [true, false] {
        let api = rig.basic(vec![lane("build", &["work-1"], 1, 0)]);
        let retry = Cell::new(crash);
        let retry_release = Cell::new(crash);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") && retry.replace(false) {
                return (503, problem("unavailable", "retry the same launch"));
            }
            if req.path.ends_with("/release") && retry_release.replace(false) {
                return (503, problem("unavailable", "retry the same release"));
            }
            if req.path.ends_with("/claims") {
                let mut claim = claimed(req, &api.base);
                claim["packet"] = json!(if crash {
                    format!("{PACKET} crash")
                } else {
                    PACKET.to_owned()
                });
                return (200, claim.to_string());
            }
            api.answer(req)
        });
        let otlp = collector();
        let mut command = rig.cmd(&api);
        with_collector(&mut command, &otlp);
        let runner = rig.run_with(command, "60");
        if crash {
            let releases = calls(&api, "/release", 2);
            assert_eq!(releases[0].body, releases[1].body);
        } else {
            calls(&api, "/asks", 1);
        }
        runner.stop();
        let seen = until(|| {
            let seen = spans(&otlp, TRACE_PATH, PACKET);
            (seen.len() >= if crash { 6 } else { 5 }).then_some(seen)
        });
        let starts = requests(&api, "/starts");
        let start = named(&seen, "cm.start");
        let launch = &attribute(start, "cm.launch_id")["stringValue"];
        assert_eq!(starts.len(), if crash { 2 } else { 1 });
        assert!(starts.iter().all(|req| req.json()["launch"] == *launch));
        let work = named(&seen, "cm.worker");
        assert!(work["traceState"].as_str().unwrap_or("").is_empty());
        if crash {
            prior = Some((launch.clone(), start["traceId"].clone()));
            assert_eq!(
                attribute(work, "cm.outcome")["stringValue"],
                "worker_failed"
            );
            let release = named(&seen, "cm.release");
            child_of(release, work);
            assert_eq!(attribute(release, "cm.launch_id")["stringValue"], *launch);
            assert_eq!(attribute(release, "cm.account")["stringValue"], "codex");
        } else {
            let (old_launch, old_trace) = prior.take().unwrap();
            assert_ne!(*launch, old_launch);
            assert_ne!(start["traceId"], old_trace);
        }
    }
}

#[test]
fn loop_without_otel_leaves_the_harness_environment_and_arguments_alone() {
    let rig = Rig::new();
    fixture(&rig);
    let api = rig.basic(vec![lane("build", &["work-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let claim = requests(&api, "/claims")[0].json();
    let tree = worker_tree(&rig, "build", claim["launch"].as_str().unwrap());
    let env = json_file(&tree, "trace-env.json");
    for key in [
        "TRACEPARENT",
        "TRACESTATE",
        "OTEL_RESOURCE_ATTRIBUTES",
        "OTEL_TRACES_EXPORTER",
    ] {
        assert!(env[key].is_null(), "{env:#?}");
    }
    assert_eq!(json_file(&tree, "args.json"), json!(["model-a", "high"]));
}
