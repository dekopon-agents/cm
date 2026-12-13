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
values = {key: value for key, value in os.environ.items()
          if key.startswith("OTEL_") or key in (
              "TRACEPARENT", "TRACESTATE", "CM_TRACE_ACCOUNT",
              "CLAUDE_CODE_ENABLE_TELEMETRY", "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA",
              "ENABLE_BETA_TRACING_DETAILED",
          )}
Path("trace-env.json").write_text(json.dumps(values))
assert not any("runner-only-" in value for value in os.environ.values())

if values.get("TRACEPARENT"):
    _, trace_id, parent, _ = values["TRACEPARENT"].split("-")
    attrs = dict(item.split("=", 1) for item in values["OTEL_RESOURCE_ATTRIBUTES"].split(","))
    attrs["service.name"] = "stand-in-worker"
    resource = {"attributes": [
        {"key": key, "value": {"stringValue": urllib.parse.unquote(value)}}
        for key, value in attrs.items()
    ]}
    span = {"name": "worker.interaction", "traceId": trace_id, "parentSpanId": parent,
            "spanId": os.urandom(8).hex(), "traceState": values.get("TRACESTATE")}
    target = values.get("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
    headers = {"Content-Type": "application/json"}
    if values.get("OTEL_EXPORTER_OTLP_TRACES_HEADERS"):
        header, value = values["OTEL_EXPORTER_OTLP_TRACES_HEADERS"].split("=", 1)
        headers[header] = value
    if values.get("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA") != "1":
        options = tomllib.loads("\n".join(sys.argv[4::2]))["otel"]
        assert options["exporter"] == options["metrics_exporter"] == "none"
        assert options["log_user_prompt"] is False
        path = Path(os.environ["CODEX_HOME"]) / "config.toml"
        configured = tomllib.loads(path.read_text()) if path.exists() else {}
        exporter = configured.get("otel", {}).get("trace_exporter", {}).get("otlp-http", {})
        # Codex merges CLI overrides into its exporter, retaining sibling fields.
        exporter.update(options.get("trace_exporter", {}).get("otlp-http", {}))
        target = exporter.get("endpoint")
        if target:
            assert exporter["protocol"] == "json"
        headers.update(exporter.get("headers", {}))
        span["attributes"] = [{"key": key, "value": {"stringValue": value}}
                              for key, value in options["span_attributes"].items()]
    if target:
        body = {"resourceSpans": [{"resource": resource, "scopeSpans": [{"spans": [span]}]}]}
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

fn codex_collector(rig: &Rig, endpoint: &str) {
    create(&rig.path("codex"));
    fs::write(
        rig.path("codex/config.toml"),
        format!(
            r#"
[otel.trace_exporter.otlp-http]
endpoint = {endpoint:?}
protocol = "json"
headers = {{ x-otel-codex-test = "codex-fixture" }}
"#
        ),
    )
    .unwrap();
}

fn json_file(tree: &Path, name: &str) -> Value {
    serde_json::from_slice(&fs::read(tree.join(name)).unwrap()).unwrap()
}

fn with_collector(command: &mut Command, otlp: &StandIn) -> String {
    let endpoint = format!("{}{TRACE_PATH}", otlp.url);
    command
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_SERVICE_NAME", "fixture-runner")
        .env("OTEL_TRACES_EXPORTER", "otlp")
        .env("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", &endpoint)
        .env("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-otel-test=fixture")
        .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/json")
        .env(
            "OTEL_RESOURCE_ATTRIBUTES",
            "deployment.environment.name=test,cm.card=old,cm.requested_card=old",
        )
        .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
        .env("OTEL_LOG_USER_PROMPTS", "1")
        .env("OTEL_LOG_ASSISTANT_RESPONSES", "1")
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
            if claim["card"] == "work-1" {
                claim["card"] = json!("work-1~child");
            }
            claim["packet"] = json!(PACKET);
            (200, claim.to_string())
        } else {
            api.answer(req)
        }
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    let endpoint = with_collector(&mut command, &otlp);
    codex_collector(&rig, &endpoint);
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
    for (lane, requested, card, account) in [
        ("build", "work-1", "work-1~child", "codex"),
        ("review", "work-2", "work-2", "claude:blue%team"),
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
        let claimed = named(&mine, "cm.claim");
        let work = named(&mine, "cm.worker");
        child_of(start, pass);
        child_of(claimed, start);
        child_of(work, start);
        assert_eq!(claim["card"], requested);
        for span in [start, claimed] {
            assert_eq!(
                attribute(span, "cm.requested_card")["stringValue"],
                requested
            );
        }
        assert!(attribute(start, "cm.card").is_null());
        assert!(attribute(work, "cm.requested_card").is_null());
        let interaction = all
            .iter()
            .find(|span| {
                span["name"] == "worker.interaction" && span["parentSpanId"] == work["spanId"]
            })
            .unwrap();
        child_of(interaction, work);
        assert_eq!(interaction["traceState"], "fixture=parent");
        for span in &mine {
            for (key, value) in [("cm.lane", lane), ("cm.account", account)] {
                assert_eq!(attribute(span, key)["stringValue"], value, "{span:#?}");
            }
        }
        for span in [claimed, work] {
            assert_eq!(attribute(span, "cm.card")["stringValue"], card, "{span:#?}");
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
        assert_eq!(env["OTEL_SERVICE_NAME"], "fixture-runner");
        assert!(
            !env["OTEL_RESOURCE_ATTRIBUTES"]
                .as_str()
                .unwrap()
                .contains("cm.requested_card")
        );
        let exporter_env = [
            ("OTEL_EXPORTER_OTLP_ENDPOINT", otlp.url.as_str()),
            ("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", endpoint.as_str()),
            ("OTEL_EXPORTER_OTLP_TRACES_HEADERS", "x-otel-test=fixture"),
            ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/json"),
        ];
        for (key, value) in exporter_env {
            if account == "codex" {
                assert!(env[key].is_null(), "{key}");
            } else {
                assert_eq!(env[key], value, "{key}");
            }
        }
        if account == "codex" {
            assert!(env["OTEL_TRACES_EXPORTER"].is_null());
        } else {
            assert_eq!(env["OTEL_TRACES_EXPORTER"], "otlp");
        }
        assert_eq!(env["OTEL_METRICS_EXPORTER"], "none");
        assert_eq!(env["OTEL_LOGS_EXPORTER"], "none");
        for key in [
            "OTEL_LOG_USER_PROMPTS",
            "OTEL_LOG_ASSISTANT_RESPONSES",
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
            assert!(config["otel"].get("trace_exporter").is_none());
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
        assert_eq!(
            request.header("x-otel-codex-test"),
            codex.then_some("codex-fixture")
        );
    }
}

#[test]
fn codex_and_cm_keep_their_collector_credentials_separate() {
    check_codex_export(true, None);
}

#[test]
fn codex_without_an_exporter_never_gets_the_runner_collector() {
    check_codex_export(false, None);
}

#[test]
fn codex_never_inherits_exporter_settings_when_tracing_is_disabled() {
    for disabled in [
        ("OTEL_SDK_DISABLED", "true"),
        ("OTEL_TRACES_EXPORTER", "none"),
        ("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "invalid"),
    ] {
        for configured in [false, true] {
            check_codex_export(configured, Some(disabled));
        }
    }
}

fn check_codex_export(configured: bool, disabled: Option<(&str, &str)>) {
    const PATH: &str = "/worker-traces?api_key=runner-only-query";
    let rig = Rig::new();
    fixture(&rig);
    let api = rig.basic(vec![lane("build", &["work-1"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut claim = claimed(req, &api.base);
            claim["packet"] = json!(PACKET);
            (200, claim.to_string())
        } else {
            api.answer(req)
        }
    });
    let cm = collector();
    let codex = collector();
    if configured {
        codex_collector(&rig, &format!("{}{TRACE_PATH}", codex.url));
    }
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &cm);
    command
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("{}{PATH}", cm.url),
        )
        .env("OTEL_EXPORTER_OTLP_HEADERS", "x-common=runner-only-common")
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "x-otel-test=runner-only-traces",
        )
        .env("OTEL_EXPORTER_OTLP_OTHER", "runner-only-option");
    if let Some((key, value)) = disabled {
        command.env(key, value);
    }
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    runner.stop();

    let claim = requests(&api, "/claims")[0].json();
    let tree = worker_tree(&rig, "build", claim["launch"].as_str().unwrap());
    let env = json_file(&tree, "trace-env.json");
    let args = json_file(&tree, "args.json");
    for key in env.as_object().unwrap().keys() {
        assert!(!key.starts_with("OTEL_EXPORTER_OTLP_"), "{key}");
    }
    assert!(env["CM_TRACE_ACCOUNT"].is_null());
    assert!(env["OTEL_TRACES_EXPORTER"].is_null());
    for data in [&args, &env] {
        let text = data.to_string();
        assert!(!text.contains("runner-only-"));
        assert!(!text.contains(&cm.url));
        assert!(!text.contains("otel.trace_exporter"));
        assert!(!text.contains(PACKET));
    }
    if disabled.is_some() {
        assert!(env["TRACEPARENT"].is_null());
        assert_eq!(
            args,
            json!([
                "model-a",
                "high",
                "-c",
                "otel.exporter=\"none\"",
                "-c",
                "otel.metrics_exporter=\"none\"",
                "-c",
                "otel.log_user_prompt=false"
            ])
        );
        assert!(cm.requests().is_empty());
        assert!(codex.requests().is_empty());
        return;
    }

    let exported = until(|| {
        let all = spans(&cm, PATH, PACKET);
        (all.iter().any(|span| span["name"] == "cm.worker")).then_some(all)
    });
    assert!(
        exported
            .iter()
            .all(|span| span["name"] != "worker.interaction")
    );
    let worker = named(&exported, "cm.worker");
    assert!(
        env["TRACEPARENT"]
            .as_str()
            .unwrap()
            .contains(worker["spanId"].as_str().unwrap())
    );
    for request in cm.requests() {
        assert_eq!(request.header("x-otel-test"), Some("runner-only-traces"));
        assert!(request.header("x-otel-codex-test").is_none());
    }
    if !configured {
        assert!(codex.requests().is_empty());
        return;
    }
    let interaction = spans(&codex, TRACE_PATH, PACKET);
    assert_eq!(
        interaction.len(),
        1,
        "the Codex exporter must keep its own destination"
    );
    child_of(named(&interaction, "worker.interaction"), worker);
    for request in codex.requests() {
        assert_eq!(request.header("x-otel-codex-test"), Some("codex-fixture"));
        assert!(request.header("x-otel-test").is_none());
        assert!(request.header("x-common").is_none());
    }
}

#[test]
fn a_hand_claim_attributes_the_start_to_the_card_the_api_returns() {
    let rig = Rig::new();
    let api = rig.basic(Vec::new());
    let base = api.base.clone();
    for actual in [Some("parent~child"), None] {
        let api = StandIn::start({
            let base = base.clone();
            move |req, _| {
                if req.path.ends_with("/claims") {
                    let mut reply = claimed(req, &base);
                    return match actual {
                        Some(card) => {
                            reply["card"] = json!(card);
                            (200, reply.to_string())
                        }
                        None => (409, problem("nothing_claimable", PACKET)),
                    };
                }
                let body = req.json();
                (
                    200,
                    json!({"lane": "build", "launch": body["launch"]}).to_string(),
                )
            }
        });
        let otlp = collector();
        let mut command = rig.cmd(&api);
        with_collector(&mut command, &otlp);
        let out = command
            .args([
                "claim", "--lane", "build", "--card", "parent", "--base", &base,
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let launch = requests(&api, "/starts")[0].json()["launch"].clone();
        let all = spans(&otlp, TRACE_PATH, PACKET);
        assert_eq!(all.len(), 2);
        let start = named(&all, "cm.start");
        let claim = named(&all, "cm.claim");
        for span in [start, claim] {
            assert_eq!(attribute(span, "cm.launch_id")["stringValue"], launch);
            assert_eq!(
                attribute(span, "cm.requested_card")["stringValue"],
                "parent"
            );
            assert_eq!(attribute(span, "cm.card")["stringValue"], json!(actual));
        }
        assert_eq!(
            attribute(claim, "cm.outcome")["stringValue"],
            if actual.is_some() {
                "claimed"
            } else {
                "nothing_claimable"
            }
        );
        let start_end = start["endTimeUnixNano"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let claim_start = claim["startTimeUnixNano"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert!(start_end <= claim_start);
    }
}

#[test]
fn failed_clone_release_keeps_the_claimed_card_without_a_worktree() {
    let rig = Rig::new();
    let missing = rig.path("missing.git");
    repositories::settings(&rig, &format!("\"a/x\" = {missing:?}"));
    let api = rig.basic(vec![lane("build", &["work"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let target = repositories::target("work-child", "a/x");
            let mut reply = repositories::reply("work-child", "work", Some(target), None);
            reply["packet"] = json!(PACKET);
            (200, reply.to_string())
        } else {
            api.answer(req)
        }
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let runner = rig.run_with(command, "60");
    calls(&api, "/release", 1);
    runner.stop();
    let launch = requests(&api, "/claims")[0].json()["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!worker_tree(&rig, "build", &launch).exists());
    let all = until(|| {
        let all = spans(&otlp, TRACE_PATH, PACKET);
        (all.len() >= 4).then_some(all)
    });
    assert_eq!(all.len(), 4, "{all:#?}");
    let start = named(&all, "cm.start");
    child_of(start, named(&all, "cm.pass"));
    assert_eq!(attribute(start, "cm.requested_card")["stringValue"], "work");
    assert!(attribute(start, "cm.card").is_null());
    let claim = named(&all, "cm.claim");
    let release = named(&all, "cm.release");
    for span in [claim, release] {
        child_of(span, start);
        assert_eq!(attribute(span, "cm.card")["stringValue"], "work-child");
    }
    for span in [start, claim, release] {
        for (key, value) in [
            ("cm.launch_id", launch.as_str()),
            ("cm.lane", "build"),
            ("cm.account", "codex"),
        ] {
            assert_eq!(attribute(span, key)["stringValue"], value, "{span:#?}");
        }
    }
}

#[test]
fn interrupted_reads_keep_the_pass_error() {
    for path in [DEMAND, EVENTS, BOARD] {
        let rig = Rig::new();
        let api = rig.basic(vec![lane("build", &["work"], 1, 0)]);
        let (release, held) = mpsc::channel();
        let api = StandIn::start(move |req, _| {
            if req.path.split('?').next() == Some(path) {
                held.recv_timeout(WAIT).unwrap();
                return (503, problem("store", "private read failure"));
            }
            api.answer(req)
        });
        let otlp = collector();
        let mut command = rig.cmd(&api);
        with_collector(&mut command, &otlp);
        let runner = rig.run_with(command, "60");
        calls(&api, path, 1);
        runner.interrupt();
        release.send(()).unwrap();
        let stderr = text(&runner.finish()).1;
        assert!(stderr.contains("Skipping starts"), "{stderr}");
        assert!(requests(&api, "/health").is_empty());
        let all = spans(&otlp, TRACE_PATH, "private read failure");
        let pass = named(&all, "cm.pass");
        assert_eq!(attribute(pass, "cm.outcome")["stringValue"], "interrupted");
        assert_eq!(pass["status"]["code"], 2, "{path}: {pass}");
        assert_eq!(pass["status"]["message"], "pass duty failed");
    }
}

#[test]
fn repeated_board_errors_mark_each_pass_but_print_once() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["work"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path == BOARD {
            return (503, problem("store", "private board failure"));
        }
        api.answer(req)
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let runner = rig.run_with(command, "1");
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    assert_eq!(stderr.matches("Skipping starts").count(), 1, "{stderr}");
    let all = spans(&otlp, TRACE_PATH, "private board failure");
    assert_eq!(all.len(), 2, "{all:#?}");
    for pass in all {
        assert_eq!(pass["name"], "cm.pass");
        assert_eq!(pass["status"]["code"], 2, "{pass}");
        assert_eq!(pass["status"]["message"], "pass duty failed");
    }
}

#[test]
fn failed_fault_filing_marks_only_the_failed_pass() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["work"], 1, 0)]);
    for seq in 2..5 {
        api.events.push(start_event(seq, "build", rig.now - 601));
    }
    let failed = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/faults") && !failed.replace(true) {
            return (503, problem("store", "private fault failure"));
        }
        api.answer(req)
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let runner = rig.run_with(command, "1");
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/faults").len(), 2, "{stderr}");
    assert_eq!(
        stderr.matches("private fault failure").count(),
        1,
        "{stderr}"
    );
    let all = spans(&otlp, TRACE_PATH, "private fault failure");
    assert_eq!(all.len(), 2, "{all:#?}");
    assert_eq!(all[0]["status"]["code"], 2, "{all:#?}");
    assert_eq!(all[0]["status"]["message"], "pass duty failed");
    assert_eq!(all[1]["status"]["code"], 0);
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
        let endpoint = with_collector(&mut command, &otlp);
        codex_collector(&rig, &endpoint);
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
    rig.profiles(&[("review", "demo")]);
    fixture(&rig);
    let api = rig
        .basic(vec![
            lane("build", &["work-1"], 1, 0),
            lane("review", &["work-2"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 2);
    runner.stop();
    for (lane, args) in [
        ("build", ["model-a", "high"]),
        ("review", ["model-b", "low"]),
    ] {
        let claim = requests(&api, &format!("/{lane}/claims"))[0].json();
        let tree = worker_tree(&rig, lane, claim["launch"].as_str().unwrap());
        assert_eq!(json_file(&tree, "trace-env.json"), json!({}));
        assert_eq!(json_file(&tree, "args.json"), json!(args));
    }
}

#[test]
fn claude_prompt_logging_stays_off_without_a_trace() {
    for mode in ["disabled", "invalid", "logs-only"] {
        let rig = Rig::new();
        rig.profiles(&[("review", "demo")]);
        fixture(&rig);
        let api = rig.basic(vec![lane("review", &["work"], 1, 0)]).serve();
        let otlp = collector();
        let mut command = rig.cmd(&api);
        with_collector(&mut command, &otlp);
        command
            .env("CLAUDE_CODE_ENABLE_TELEMETRY", "1")
            .env("ENABLE_BETA_TRACING_DETAILED", "1");
        match mode {
            "disabled" => command.env("OTEL_TRACES_EXPORTER", "none"),
            "invalid" => command.env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "invalid"),
            _ => command
                .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
                .env_remove("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
                .env("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", &otlp.url),
        };
        let runner = rig.run_with(command, "60");
        let launch = calls(&api, "/claims", 1)[0].json()["launch"].clone();
        calls(&api, "/asks", 1);
        runner.stop();
        let tree = worker_tree(&rig, "review", launch.as_str().unwrap());
        let env = json_file(&tree, "trace-env.json");
        assert!(env["TRACEPARENT"].is_null());
        assert!(otlp.requests().is_empty());
        assert_eq!(env["OTEL_LOGS_EXPORTER"], "none", "{mode}");
        for key in [
            "OTEL_LOG_USER_PROMPTS",
            "OTEL_LOG_ASSISTANT_RESPONSES",
            "OTEL_LOG_TOOL_DETAILS",
            "OTEL_LOG_TOOL_CONTENT",
            "OTEL_LOG_RAW_API_BODIES",
            "ENABLE_BETA_TRACING_DETAILED",
        ] {
            assert_eq!(env[key], "0", "{mode}: {key}");
        }
    }
}

#[test]
fn closed_claim_release_keeps_the_returned_card() {
    check_closed_claim("release", &["--claim", "opaque-id", "--reason", PACKET]);
}

#[test]
fn closed_claim_verdict_keeps_the_returned_card() {
    check_closed_claim("verdict", &["--claim", "opaque-id", "--verdict", "accept"]);
}

#[test]
fn closed_claim_retry_keeps_the_returned_card() {
    let claim = check_closed_claim("claim", &["--card", "parent"]);
    assert_eq!(
        attribute(&claim, "cm.requested_card")["stringValue"],
        "parent"
    );
    assert_eq!(attribute(&claim, "cm.outcome")["stringValue"], "failed");
}

fn check_closed_claim(command: &str, args: &[&str]) -> Value {
    let rig = Rig::new();
    let api = StandIn::start(|_, _| {
        let closed = json!({"code":"claim_closed", "card":"parent~child", "sentence":PACKET});
        (409, closed.to_string())
    });
    let otlp = collector();
    let mut cmd = rig.cmd(&api);
    with_collector(&mut cmd, &otlp);
    let out = cmd
        .args([command, "--lane", "build", "--launch", "launch-1"])
        .args(args)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("refused claim_closed"),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.requests().len(), 1);
    let all = spans(&otlp, TRACE_PATH, PACKET);
    let span = named(&all, &format!("cm.{command}"));
    assert_eq!(span["status"]["code"], 2);
    assert_eq!(attribute(span, "cm.launch_id")["stringValue"], "launch-1");
    assert_eq!(attribute(span, "cm.lane")["stringValue"], "build");
    assert_eq!(attribute(span, "cm.card")["stringValue"], "parent~child");
    span.clone()
}

#[test]
fn a_hand_release_recovers_the_launch_and_receipt_card() {
    check_hand_report("release", "cm.release", ["--reason", PACKET]);
}

#[test]
fn a_hand_verdict_recovers_the_launch_and_receipt_card() {
    check_hand_report("verdict", "cm.verdict", ["--verdict", "accept"]);
}

fn check_hand_report(command: &str, span: &str, args: [&str; 2]) {
    let rig = Rig::new();
    let state = rig.basic(Vec::new());
    let base = state.base.clone();
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut reply = claimed(req, &state.base);
            reply["claim"] = json!("opaque-id");
            reply["card"] = json!("parent~child");
            return (200, reply.to_string());
        }
        let receipt = if req.path.ends_with("/result") {
            json!({"kind":"judged", "card":"parent~child", "verdict":"accept"})
        } else if req.path.ends_with("/release") {
            json!({"kind":"released", "card":"parent~child"})
        } else {
            return state.answer(req);
        };
        (
            200,
            json!({"repeated":false, "receipt":receipt, "opened":[]}).to_string(),
        )
    });
    let otlp = collector();
    let run = |args: &[&str]| {
        let mut cmd = rig.cmd(&api);
        with_collector(&mut cmd, &otlp);
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
    };
    run(&[
        "claim", "--lane", "build", "--card", "parent", "--base", &base,
    ]);
    let report_args = [
        command,
        "--lane",
        "build",
        "--claim",
        "opaque-id",
        args[0],
        args[1],
    ];
    run(&report_args);
    let launch = requests(&api, "/starts")[0].json()["launch"].clone();
    let all = spans(&otlp, TRACE_PATH, PACKET);
    let report = named(&all, span);
    assert_eq!(attribute(report, "cm.launch_id")["stringValue"], launch);
    assert_eq!(attribute(report, "cm.card")["stringValue"], "parent~child");
    assert!(!all.iter().any(|s| s.to_string().contains("opaque-id")));

    // Only the launch is kept. An unreadable record cannot prevent the
    // report or hide the card in its receipt.
    let mut entries = fs::read_dir(rig.path("state/cm/demo/trace-launches")).unwrap();
    let record = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    assert!(!record.to_str().unwrap().contains("opaque-id"));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&record).unwrap()).unwrap(),
        launch
    );
    fs::write(record, "{").unwrap();
    let retry = collector();
    let mut cmd = rig.cmd(&api);
    with_collector(&mut cmd, &retry);
    let out = cmd.args(report_args).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("could not recover the trace launch"));
    let all = spans(&retry, TRACE_PATH, PACKET);
    let report = named(&all, span);
    assert!(attribute(report, "cm.launch_id").is_null());
    assert_eq!(attribute(report, "cm.card")["stringValue"], "parent~child");
}

#[test]
fn resend_preserves_the_worker_account_on_release() {
    check_resend("release", "cm.release");
}

#[test]
fn resend_preserves_the_worker_account_on_verdict() {
    check_resend("verdict", "cm.verdict");
}

#[test]
fn resend_preserves_the_worker_account_on_setup_failure() {
    check_resend("setup", "cm.release");
}

fn check_resend(case: &'static str, span: &str) {
    let rig = Rig::new();
    rig.profiles(&[("review", "demo")]);
    if case == "setup" {
        let origin = rig.path("mapped/origin.git");
        repository(&rig.path("mapped"), &[("source", "no main\n")]);
        sh(&origin, &["branch", "-m", "other"]);
        rig.settings(&format!(
            "{}{}\n[repositories]\n\"a/x\" = {origin:?}",
            default_harnesses(),
            rig.lane_settings("review", "profile = \"demo\"")
        ));
    }
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat > packet-seen
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
"#,
    );
    let state = rig.basic(vec![lane("review", &["work"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let reply = match case {
                "setup" => repositories::reply(
                    "work",
                    "work",
                    Some(repositories::target("work", "a/x")),
                    None,
                ),
                "verdict" => repositories::reply("work", "review", None, Some(&state.base)),
                _ => claimed(req, &state.base),
            };
            return (200, reply.to_string());
        }
        if req.path.ends_with("/release") || req.path.ends_with("/result") {
            return (503, problem("unavailable", PACKET));
        }
        state.answer(req)
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    command.env("CM_PATIENCE_SECONDS", "0");
    let runner = rig.run_with(command, "60");
    let claim = calls(&api, "/claims", 1)[0].json();
    let launch = claim["launch"].as_str().unwrap();
    let tree = worker_tree(&rig, "review", launch);
    until(|| tree.join(".cm/unsent.json").exists().then_some(()));
    runner.stop();
    let failed = until(|| {
        let all = spans(&otlp, TRACE_PATH, PACKET);
        all.into_iter().find(|s| s["name"] == span)
    });
    assert_eq!(failed["status"]["code"], 2);
    let up = StandIn::start(|req, _| {
        let receipt = if req.path.ends_with("/result") {
            json!({"kind":"judged", "card":"work", "verdict":"accept"})
        } else {
            json!({"kind":"released", "card":"work"})
        };
        (
            200,
            json!({"repeated":false, "receipt":receipt, "opened":[]}).to_string(),
        )
    });
    let retry = collector();
    let mut command = rig.cmd(&up);
    with_collector(&mut command, &retry);
    let out = command
        .env("CM_TRACE_ACCOUNT", "codex")
        .args(["work", "--resend", "--worktree"])
        .arg(&tree)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let resent = up.requests();
    assert_eq!(resent.len(), 1);
    let original = requests(&api, &resent[0].path);
    assert_eq!(resent[0].json(), original[0].json());
    assert_eq!(resent[0].json()["setup"] == true, case == "setup");
    let all = spans(&retry, TRACE_PATH, PACKET);
    for report in [&failed, named(&all, span)] {
        for (key, value) in [
            ("cm.account", "claude:demo"),
            ("cm.launch_id", launch),
            ("cm.lane", "review"),
            ("cm.card", "work"),
        ] {
            assert_eq!(attribute(report, key)["stringValue"], value, "{case} {key}");
        }
    }
}
