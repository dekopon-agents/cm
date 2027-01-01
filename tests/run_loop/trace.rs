use super::*;
use common::telemetry::{
    TRACEPARENT, api_span, attribute, child_of, collector, named, sent_in, spans, untraced,
};

use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest as Batch, ExportTraceServiceResponse as Ack,
    trace_service_client::TraceServiceClient,
};

const PACKET: &str = "private packet sentinel used only on stdin";
const TRACE_PATH: &str = "/worker-traces";

/// The two stand-in harnesses export an interaction using the context and metadata they
/// received. Codex writes its attributes on the span, while Claude writes them on the resource.
pub(super) const WORKER: &str = r#"#!/usr/bin/env python3
import http.client, json, os, signal, socket, subprocess, sys, tomllib, urllib.parse
from pathlib import Path

if sys.argv[1:] in (["login", "status"], ["auth", "status"]):
    sys.exit(2)
packet = sys.stdin.read()
Path("packet-seen").write_text(packet)
if (Path(os.environ["CODEX_HOME"]) / "AGENTS.md").is_file():
    Path("personal").touch()
assert not any("runner-only-" in value for value in [*sys.argv, *os.environ.values()])
for root in [Path(".cm"), Path(os.environ["CODEX_HOME"]), Path.home()]:
    for file in root.rglob("*"):
        if file.is_file():
            assert b"runner-only-" not in file.read_bytes()
Path("args.json").write_text(json.dumps(sys.argv[1:]))
values = {key: value for key, value in os.environ.items()
          if key.startswith("OTEL_") or key in (
              "TRACEPARENT", "TRACESTATE", "CM_TRACE_ACCOUNT",
              "CLAUDE_CODE_ENABLE_TELEMETRY", "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA",
              "ENABLE_BETA_TRACING_DETAILED",
          )}
Path("trace-env.json").write_text(json.dumps(values))

def merge(base, layer):
    for key, value in layer.items():
        if isinstance(value, dict) and isinstance(base.get(key), dict):
            merge(base[key], value)
        else:
            base[key] = value

target = None
headers = {"content-type": "application/json", "X-Worker": "worker-header",
           "X-Otel-Test": "overwrite", "Authorization": "worker-header"}
labels = {}
if len(sys.argv) > 3:
    if sys.argv[1] == "exec":
        assert sys.argv[2:6] == ["--output-last-message", ".cm/result.json", "--output-schema", ".cm/result.schema.json"]
        options = sys.argv[6:]
        if "--" in options:
            options = options[:options.index("--")]
        overrides = [value for flag, value in zip(options, options[1:]) if flag == "-c"]
    else:
        overrides = sys.argv[4::2]
    path = Path(os.environ["CODEX_HOME"]) / "config.toml"
    config = tomllib.loads(path.read_text()) if path.exists() else {}
    for override in overrides:
        merge(config, tomllib.loads(override))
    options = config["otel"]
    assert options["exporter"] == options["metrics_exporter"] == "none"
    assert options["log_user_prompt"] is False
    if helper := options.get("headers_helper"):
        headers.update(json.loads(subprocess.check_output(helper, shell=True)))
    exporter = options.get("trace_exporter", "none")
    if exporter != "none":
        assert list(exporter) == ["otlp-http"]
        exporter = exporter["otlp-http"]
        target = exporter["endpoint"]
        assert exporter["protocol"] == "json"
        headers.update(exporter.get("headers", {}))
    labels = options.get("span_attributes", {})
elif values.get("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA") == "1":
    # Claude applies managed settings over launch defaults.
    if "MANAGED_ENDPOINT" in os.environ:
        values["OTEL_EXPORTER_OTLP_ENDPOINT"] = os.environ["MANAGED_ENDPOINT"]
    target = values.get("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT") or values["OTEL_EXPORTER_OTLP_ENDPOINT"] + "/v1/traces"

if target:
    _, trace_id, parent, _ = values["TRACEPARENT"].split("-")
    attrs = dict(item.split("=", 1) for item in values["OTEL_RESOURCE_ATTRIBUTES"].split(","))
    attrs.update({"service.name": "worker-resource", "cm.card": "worker-resource", "extra": "worker-resource"})
    resource = {"attributes": [
        {"key": key, "value": {"stringValue": urllib.parse.unquote(value)}}
        for key, value in attrs.items()
    ]}
    name = "codex.exec" if len(sys.argv) > 3 else "worker.interaction"
    span = {"name": name, "traceId": trace_id, "parentSpanId": parent,
            "spanId": os.urandom(8).hex(), "traceState": values.get("TRACESTATE", ""),
            "attributes": [{"key": key, "value": {"stringValue": value}}
                           for key, value in labels.items()]}
    span["attributes"].extend({"key": key, "value": {"stringValue": "wrong"}}
                              for key in ["cm.card", "cm.work_card", "cm.epoch", "cm.launch_id", "cm.lane", "service.name"])
    body = {"resourceSpans": [{"resource": resource, "scopeSpans": [{"spans": [span]}]}]}
    Path("relay-url").write_text(target)
    def send(url, data, status, method="POST"):
        parsed = urllib.parse.urlsplit(url)
        client = http.client.HTTPConnection(parsed.netloc, timeout=5)
        client.request(method, parsed.path + ("?" + parsed.query if parsed.query else ""), data, headers)
        with client.getresponse() as response:
            assert response.status == status
            assert response.read() == (b"{}" if status == 200 else b"")
            assert not response.headers.get("Location")
            if "PROBE_RELAY" in os.environ:
                assert response.will_close
        client.close()
    if "PROBE_RELAY" in os.environ:
        for path in ["/v1/logs", "/v1/metrics", "/v1/traces?query", "/"]:
            send(urllib.parse.urljoin(target, path), json.dumps(body).encode(), 404)
        send(target, b"", 404, "GET")
        send(target, b"invalid", 400)
        send(target, b'{"resourceLogs":[{}]}', 400)
        send(target, b'{"resourceMetrics":[{}]}', 400)
        send(target, b'{"resourceSpans":[{"scopeSpans":[{"spans":[{}]}]}]}', 400)
        headers["content-type"] = "application/x-protobuf"
        send(target, b"invalid", 400)
        del headers["content-type"]
        send(target, b" " * (4 * 1024 * 1024 + 1), 413)
    if "crash" in packet:
        # Leave a partial request open while the next export completes.
        partial = socket.create_connection(("127.0.0.1", urllib.parse.urlsplit(target).port))
        partial.sendall(b"POST /v1/traces HTTP/1.1\r\nContent-Length: 99\r\nContent-Type: application/json\r\n\r\n{")
    send(target, json.dumps(body).encode(), int(os.getenv("EXPORT_STATUS", "200")))

if "crash" in packet:
    os.kill(os.getpid(), signal.SIGKILL)
if values.get("CLAUDE_CODE_ENHANCED_TELEMETRY_BETA") == "1":
    print('{"total_cost_usd":0.75,"usage":{"input_tokens":10,"cache_creation_input_tokens":3,"cache_read_input_tokens":8,"output_tokens":4}}')
else:
    print('{"usage":{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4}}')
if packet.endswith("stage work"):
    Path("source").write_text("new content")
    result = {"summary": "Update source"}
elif "stage " in packet:
    print('{"type":"item.completed","item":{"id":"one","type":"command_execution","exit_code":0}}')
    result = {"verdict":"accept","findings":[],"blocked":None}
else:
    result = {"ask": packet}
Path(".cm/result.json").write_text(json.dumps(result))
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
[otel]
headers_helper = "touch helper-ran && echo '{{}}'"
span_attributes = {{ "user.label" = "my-label", "cm.account" = "overridden" }}
exporter = {{ otlp-http = {{ endpoint = {endpoint:?}, protocol = "json" }} }}
metrics_exporter = {{ otlp-http = {{ endpoint = {endpoint:?}, protocol = "json" }} }}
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
            "deployment.environment.name=test,cm.card=old,cm.requested_card=old,cm.epoch=old,cm.work_card=old,service.name=old,service.version=old",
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

fn launch_spans(all: &[Value]) -> Vec<&Value> {
    all.iter()
        .filter(|s| !matches!(s["name"].as_str(), Some("cm.api" | "cm.pass" | "cm.host")))
        .collect()
}

fn worker_tree(rig: &Rig, lane: &str, launch: &str) -> PathBuf {
    rig.path(&format!("trees.noindex/{lane}/{launch}"))
}

#[test]
fn loop_workers_trace_their_actual_claims_and_asks() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("review", "claude-print", "claude-model-b", "low"),
    ]);
    create(&rig.path("home/.claude-blue%team"));
    rig.settings(
        &[
            default_harnesses(),
            rig.lane_settings("build", ""),
            rig.lane_settings("review", ""),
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
        (launch_spans(&spans).len() >= 10).then_some(spans)
    });
    assert_eq!(launch_spans(&all).len(), 10, "{all:#?}");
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
        assert_eq!(mine.len(), 4, "{mine:#?}");
        let start = named(&mine, "cm.start");
        let claimed = named(&mine, "cm.claim");
        let work = named(&mine, "cm.worker");
        assert_eq!(start["traceId"], "4bf92f3577b34da6a3ce929d0e0e4736");
        assert_eq!(start["parentSpanId"], "00f067aa0ba902b7");
        child_of(named(&mine, "cm.ask"), work);
        assert_eq!(attribute(work, "cm.outcome")["stringValue"], "ask");
        child_of(claimed, start);
        child_of(work, start);
        assert_eq!(claim["card"], requested);
        for span in [start, claimed] {
            assert_eq!(
                attribute(span, "cm.requested_card")["stringValue"],
                requested
            );
        }
        assert!(attribute(work, "cm.requested_card").is_null());
        let interaction = named(
            &all,
            if account == "codex" {
                "codex.exec"
            } else {
                "worker.interaction"
            },
        );
        child_of(interaction, work);
        assert_eq!(interaction["traceState"], "fixture=parent");
        for span in mine.iter().chain([interaction]) {
            for (key, value) in [
                ("cm.epoch", "demo"),
                ("cm.work_card", card),
                ("cm.card", card),
                ("cm.launch_id", launch),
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
        if account == "codex" {
            assert_eq!(attribute(work, "cm.cost_usd")["doubleValue"], 0.000_062);
        } else {
            assert_eq!(attribute(work, "cm.cost_usd")["doubleValue"], 0.75);
            assert_eq!(
                attribute(work, "gen_ai.usage.cache_creation.input_tokens")["intValue"],
                "3"
            );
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
        assert!(env["OTEL_EXPORTER_OTLP_TRACES_ENDPOINT"].is_null());
        assert!(env["OTEL_EXPORTER_OTLP_TRACES_HEADERS"].is_null());
        if account == "codex" {
            assert!(env["OTEL_EXPORTER_OTLP_ENDPOINT"].is_null());
            assert!(env["OTEL_TRACES_EXPORTER"].is_null());
            assert_eq!(
                attribute(interaction, "user.label")["stringValue"],
                "my-label"
            );
            assert_eq!(attribute(interaction, "cm.account")["stringValue"], "codex");
            assert!(!tree.join("helper-ran").exists());
        } else {
            assert_eq!(env["OTEL_TRACES_EXPORTER"], "otlp");
            assert_eq!(env["OTEL_EXPORTER_OTLP_PROTOCOL"], "http/json");
            assert!(
                env["OTEL_EXPORTER_OTLP_ENDPOINT"]
                    .as_str()
                    .unwrap()
                    .starts_with("http://127.0.0.1:")
            );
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
            ("cm.epoch", "demo"),
            ("cm.work_card", card),
            (
                "service.name",
                if account == "codex" {
                    "cm-worker-codex"
                } else {
                    "cm-worker-claude"
                },
            ),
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
                config["otel"]["trace_exporter"]["otlp-http"]["endpoint"]
                    .as_str()
                    .unwrap(),
                fs::read_to_string(tree.join("relay-url")).unwrap()
            );
            let attrs = &config["otel"]["span_attributes"];
            for (key, value) in [
                ("cm.launch_id", launch),
                ("cm.card", card),
                ("cm.work_card", card),
                ("cm.lane", lane),
                ("cm.account", account),
            ] {
                assert_eq!(attrs[key].as_str(), Some(value));
            }
            assert_eq!(config["otel"]["exporter"].as_str(), Some("none"));
            assert_eq!(config["otel"]["metrics_exporter"].as_str(), Some("none"));
            assert_eq!(config["otel"]["log_user_prompt"].as_bool(), Some(false));
        } else {
            assert_eq!(args, ["claude-model-b", "low"]);
            assert_eq!(env["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
            assert_eq!(env["CLAUDE_CODE_ENHANCED_TELEMETRY_BETA"], "1");
        }
    }
    for request in otlp.requests() {
        assert_eq!(request.header("x-otel-test"), Some("fixture"));
        for group in request.json()["resourceSpans"].as_array().unwrap() {
            let resource = &group["resource"];
            assert!(
                attribute(resource, "service.version")["stringValue"]
                    .as_str()
                    .unwrap()
                    .starts_with(env!("CARGO_PKG_VERSION"))
            );
            if group["scopeSpans"][0]["spans"][0]["name"]
                .as_str()
                .unwrap()
                .starts_with("cm.")
            {
                assert_eq!(attribute(resource, "service.name")["stringValue"], "cm");
            }
        }
        assert_scrubbed(&request);
    }
}

fn assert_scrubbed(request: &Request) {
    for name in ["x-otel-codex-test", "x-worker", "authorization"] {
        assert!(request.header(name).is_none(), "{name}");
    }
    assert!(!String::from_utf8_lossy(&request.body).contains("worker-resource"));
}

#[test]
fn codex_routes_only_to_the_relay_and_keeps_user_span_labels() {
    check_codex_export(true, None);
}

#[test]
fn codex_without_user_configuration_joins_the_runner_trace() {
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
    let config = rig.path("codex/config.toml");
    let original = fs::read(&config).ok();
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
        assert!(!text.contains(&codex.url));
        assert!(!text.contains(PACKET));
    }
    assert_eq!(fs::read(&config).ok(), original);
    assert!(!tree.join("helper-ran").exists());
    assert!(codex.requests().is_empty());
    if disabled.is_some() {
        assert!(env["TRACEPARENT"].is_null());
        assert!(
            args.as_array()
                .unwrap()
                .iter()
                .any(|arg| arg == "otel.trace_exporter=\"none\"")
        );
        assert!(cm.requests().is_empty());
        return;
    }

    let exported = until(|| {
        let all = spans(&cm, PATH, PACKET);
        (all.iter().any(|span| span["name"] == "cm.worker")).then_some(all)
    });
    let worker = named(&exported, "cm.worker");
    assert!(
        env["TRACEPARENT"]
            .as_str()
            .unwrap()
            .contains(worker["spanId"].as_str().unwrap())
    );
    for request in cm.requests() {
        assert_eq!(request.header("x-otel-test"), Some("runner-only-traces"));
        assert!(request.header("x-common").is_none());
        assert_scrubbed(&request);
    }
    let interaction = named(&exported, "codex.exec");
    child_of(interaction, worker);
    assert_eq!(attribute(interaction, "cm.account")["stringValue"], "codex");
    if configured {
        assert_eq!(
            attribute(interaction, "user.label")["stringValue"],
            "my-label"
        );
    }
    assert_closed(&tree);
}

fn assert_closed(tree: &Path) {
    let url = fs::read_to_string(tree.join("relay-url")).unwrap();
    let addr = url
        .strip_prefix("http://127.0.0.1:")
        .unwrap()
        .strip_suffix("/v1/traces")
        .unwrap();
    assert!(std::net::TcpStream::connect(("127.0.0.1", addr.parse::<u16>().unwrap())).is_err());
}

#[test]
fn relay_rejects_non_traces_and_does_not_follow_or_return_redirects() {
    let rig = Rig::new();
    fixture(&rig);
    let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
    let destination = collector();
    let location = destination.url.clone();
    let source = StandIn::start_with(move |_, _| Reply::<Vec<u8>>::Redirect(307, location.clone()));
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &source);
    command.env("PROBE_RELAY", "1").env("EXPORT_STATUS", "502");
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let all = spans(&source, TRACE_PATH, PACKET);
    named(&all, "codex.exec");
    for request in source.requests() {
        assert_scrubbed(&request);
        assert_eq!(request.header("x-otel-test"), Some("fixture"));
    }
    assert!(destination.requests().is_empty());
}

#[test]
fn relay_exports_protobuf_with_the_common_runner_headers_by_default() {
    use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
    use prost::Message;

    let rig = Rig::new();
    fixture(&rig);
    let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
    let otlp = StandIn::start(|_, _| (200, Vec::<u8>::new()));
    let mut command = rig.cmd(&api);
    command.env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url).env(
        "OTEL_EXPORTER_OTLP_HEADERS",
        "x-common=runner-only-a%20b,x-second=two",
    );
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let mut names = Vec::new();
    for request in otlp.requests() {
        assert_eq!(request.path, "/v1/traces");
        assert_eq!(
            request.header("content-type"),
            Some("application/x-protobuf")
        );
        assert_eq!(request.header("x-common"), Some("runner-only-a b"));
        assert_eq!(request.header("x-second"), Some("two"));
        assert_scrubbed(&request);
        let batch = ExportTraceServiceRequest::decode(request.body.as_slice()).unwrap();
        for group in batch.resource_spans {
            for scope in group.scope_spans {
                names.extend(scope.spans.into_iter().map(|span| span.name));
            }
        }
    }
    assert!(names.iter().any(|name| name == "codex.exec"));
}

async fn grpc_collector() -> (
    std::net::SocketAddr,
    tokio::sync::mpsc::UnboundedReceiver<tonic::Request<Batch>>,
    tokio::task::JoinHandle<()>,
) {
    use hyper::server::conn::http2;
    use hyper_util::rt::{TokioExecutor, TokioIo};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let tx = tx.clone();
            tokio::spawn(async move {
                let service = hyper::service::service_fn(move |req| {
                    let tx = tx.clone();
                    async move {
                        let method = tower::service_fn(move |request: tonic::Request<Batch>| {
                            tx.send(request).unwrap();
                            std::future::ready(Ok(tonic::Response::new(Ack::default())))
                        });
                        Ok::<_, std::convert::Infallible>(
                            tonic::server::Grpc::new(tonic_prost::ProstCodec::default())
                                .unary(method, req)
                                .await,
                        )
                    }
                });
                http2::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(stream), service)
                    .await
                    .unwrap();
            });
        }
    });
    (addr, rx, server)
}

#[tokio::test]
async fn codex_grpc_exporter_uses_the_relay_and_fresh_metadata() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
    create(&rig.path("codex"));
    fs::write(
        rig.path("codex/config.toml"),
        r#"
[otel.trace_exporter.otlp-grpc]
endpoint = "http://127.0.0.1:1"
headers = { x-worker = "worker-header" }
"#,
    )
    .unwrap();
    // Keep the harness alive while the test sends a gRPC export on its behalf.
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat > packet-seen
shift 2
while [ "$#" -ge 2 ]; do echo "$2" >> options; shift 2; done
touch ready
i=0; while [ ! -f finish ] && [ "$i" -lt 600 ]; do sleep .05; i=$((i+1)); done
echo '{"ask":"finished"}' > .cm/result.json
"#,
    );
    let (addr, mut rx, server) = grpc_collector().await;
    let mut command = rig.cmd(&api);
    command
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://{addr}"))
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "grpc")
        .env("OTEL_EXPORTER_OTLP_HEADERS", "x-common=runner-only-common");
    let runner = rig.run_with(command, "60");
    let claim = calls(&api, "/claims", 1)[0].json();
    let tree = worker_tree(&rig, "build", claim["launch"].as_str().unwrap());
    until(|| tree.join("ready").exists().then_some(()));
    let config: toml::Table =
        toml::from_str(&fs::read_to_string(tree.join("options")).unwrap()).unwrap();
    let endpoint = config["otel"]["trace_exporter"]["otlp-grpc"]["endpoint"]
        .as_str()
        .unwrap();
    assert!(endpoint.starts_with("http://127.0.0.1:"));
    assert_ne!(endpoint, format!("http://{addr}"));
    let mut client = TraceServiceClient::connect(endpoint.to_owned())
        .await
        .unwrap();
    let batch: Batch = serde_json::from_value(json!({"resourceSpans": [{
        "resource": {"attributes":[{"key":"extra","value":{"stringValue":"worker-resource"}}]},
        "scopeSpans": [{"spans": [{"name":"codex.exec",
        "traceId":"4bf92f3577b34da6a3ce929d0e0e4736","spanId":"00f067aa0ba902b7"},
        {"name":"receiving","traceId":"4bf92f3577b34da6a3ce929d0e0e4736","spanId":"00f067aa0ba902b9"}]},
        {"spans":[{"name":"run_turn","traceId":"4bf92f3577b34da6a3ce929d0e0e4736",
        "spanId":"00f067aa0ba902b8","attributes":[{"key":"cm.work_card","value":{"stringValue":"other"}}]}]}]
    }]}))
    .unwrap();
    let mut request = tonic::Request::new(batch);
    request
        .metadata_mut()
        .insert("x-worker", "worker-header".parse().unwrap());
    client.export(request).await.unwrap();
    // The SDK can flush cm spans before the harness exports.
    // The relay has waited for the collector's acknowledgement by this point.
    let received = loop {
        let received = rx.try_recv().unwrap();
        let first = &received.get_ref().resource_spans[0].scope_spans[0].spans[0];
        if first.name == "codex.exec" {
            break received;
        }
        assert!(matches!(
            first.name.as_str(),
            "cm.start" | "cm.claim" | "cm.api" | "cm.pass" | "cm.host"
        ));
    };
    assert!(received.metadata().get("x-worker").is_none());
    assert_eq!(
        received.metadata().get("x-common").unwrap(),
        "runner-only-common"
    );
    let batch = serde_json::to_value(received.into_inner()).unwrap();
    assert!(!batch.to_string().contains("worker-resource"));
    assert!(!batch.to_string().contains("receiving"));
    assert_eq!(
        batch["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["name"],
        "codex.exec"
    );
    let detail = &batch["resourceSpans"][0]["scopeSpans"][1]["spans"][0];
    assert_eq!(detail["name"], "run_turn");
    assert_eq!(attribute(detail, "cm.work_card")["stringValue"], "work");
    assert_eq!(
        attribute(detail, "cm.launch_id")["stringValue"],
        claim["launch"]
    );
    fs::write(tree.join("finish"), "").unwrap();
    tokio::task::spawn_blocking(move || {
        calls(&api, "/asks", 1);
        runner.stop();
    })
    .await
    .unwrap();
    server.abort();
}

fn manual_worker(rig: &Rig, lane: &str) -> StandIn {
    let api = rig.basic(Vec::new()).serve();
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let out = command
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "x-otel-test=runner-only-traces",
        )
        .args([
            "work",
            "--lane",
            lane,
            "--launch",
            "manual",
            "--card",
            "work",
            "--lanes",
            LANES,
            "--settings",
            "settings.toml",
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    otlp
}

#[test]
fn relay_keeps_one_span_per_codex_action_and_all_of_claude() {
    // Codex 0.177.4, with invented IDs and values. The last response piece
    // carries usage. Its stream and the sampling timer share a request parent.
    let rig = Rig::new();
    rig.profiles(&[("review", "demo")]);
    common::executable(
        &rig.path("bin/harness"),
        r#"#!/usr/bin/env python3
import json, os, sys, tomllib, urllib.request
from pathlib import Path
sys.stdin.read()
# The exporter can start its own trace instead of inheriting cm's.
trace = "0123456789abcdef0123456789abcdef"
if len(sys.argv) > 3:
    target = tomllib.loads("\n".join(sys.argv[4::2]))["otel"]["trace_exporter"]["otlp-http"]["endpoint"]
else:
    target = os.environ["OTEL_EXPORTER_OTLP_ENDPOINT"] + "/v1/traces"
def span(name, id, parent, **extra):
    return dict(name=name, traceId=trace, spanId=f"{id:016x}",
                parentSpanId=f"{parent:016x}" if parent else "", **extra)
def send(*spans):
    body = {"resourceSpans": [{"scopeSpans": [{"spans": spans}]}]}
    with urllib.request.urlopen(target, json.dumps(body).encode(), timeout=5) as reply:
        assert reply.status == 200
send(span("receiving", 10, 5), span("handle_responses", 11, 5),
     span("handle_responses", 12, 5, attributes=[
         {"key":"gen_ai.usage.input_tokens","value":{"intValue":"101"}},
         {"key":"gen_ai.usage.output_tokens","value":{"intValue":"11"}}]),
     span("codex.sampling", 13, 4, startTimeUnixNano="100", endTimeUnixNano="190"))
# Tool work can fill another batch before the stream closes.
send(span("tool_dispatch.exclusive_lock", 21, 9))
send(span("dispatch_tool_call_with_state", 9, 8, events=[{"name":"result","attributes":[
         {"key":"tool_name","value":{"stringValue":"exec_command"}}]}]),
     span("exec_command", 8, 7), span("handle_responses", 7, 5),
     span("receiving_stream", 5, 4), span("try_run_sampling_request", 4, 3),
     span("run_sampling_request", 3, 2),
     span("model_client.stream_responses_api", 22, 24), span("codex.compaction", 23, 24),
     span("run_auto_compact", 24, 2, startTimeUnixNano="200", endTimeUnixNano="280",
          attributes=[{"key":"reason","value":{"stringValue":"ContextLimit"}},
                      {"key":"phase","value":{"stringValue":"MidTurn"}}]),
     span("run_turn", 2, 14),
     span("session_task.run", 14, None), span("codex.exec", 1, None),
     span("session_task.turn", 25, None))
send(span("handle_responses", 19, 20, attributes=[
         {"key":"gen_ai.usage.input_tokens","value":{"intValue":"102"}}]),
     span("receiving_stream", 20, 16), span("future.name", 15, 2),
     span("try_run_sampling_request", 16, 15),
     span("dispatch_tool_call_with_state", 17, 18))
send(span("unknown.parent", 18, 2))
Path(".cm/result.json").write_text('{"ask":"finished"}')
"#,
    );
    for lane in ["build", "review"] {
        let otlp = manual_worker(&rig, lane);
        let all = spans(&otlp, TRACE_PATH, PACKET);
        let worker = named(&all, "cm.worker");
        let batches: Vec<_> = otlp
            .requests()
            .into_iter()
            .map(|r| r.json()["resourceSpans"][0].clone())
            .filter(|r| attribute(&r["resource"], "service.name")["stringValue"] != "cm")
            .map(|r| r["scopeSpans"][0]["spans"].as_array().unwrap().clone())
            .collect();
        let ids: Vec<Vec<_>> = batches
            .iter()
            .map(|batch| {
                batch
                    .iter()
                    .map(|s| u64::from_str_radix(s["spanId"].as_str().unwrap(), 16).unwrap())
                    .collect()
            })
            .collect();
        if lane == "review" {
            assert_eq!(
                ids,
                [
                    vec![10, 11, 12, 13],
                    vec![21],
                    vec![9, 8, 7, 5, 4, 3, 22, 23, 24, 2, 14, 1, 25],
                    vec![19, 20, 15, 16, 17],
                    vec![18]
                ]
            );
            child_of(&batches[2][0], &batches[2][1]);
            assert_eq!(batches[2][0]["traceId"], "0123456789abcdef0123456789abcdef");
            child_of(&batches[3][4], &batches[4][0]);
            assert_eq!(
                attribute(&batches[0][2], "gen_ai.usage.input_tokens")["intValue"],
                "101"
            );
            continue;
        }
        assert_eq!(ids, [vec![9, 4, 24, 2, 1], vec![16, 17]]);
        let [tool, request, compact, turn, run] = batches[0].as_slice() else {
            unreachable!()
        };
        child_of(tool, request);
        child_of(request, turn);
        child_of(compact, turn);
        assert_eq!(attribute(compact, "reason")["stringValue"], "ContextLimit");
        assert_eq!(attribute(compact, "phase")["stringValue"], "MidTurn");
        assert_eq!(compact["startTimeUnixNano"], "200");
        assert_eq!(compact["endTimeUnixNano"], "280");
        child_of(turn, worker);
        child_of(run, worker);
        child_of(&batches[1][0], turn);
        assert_eq!(
            attribute(&batches[1][0], "gen_ai.usage.input_tokens")["intValue"],
            "102"
        );
        child_of(&batches[1][1], worker);
        assert_eq!(
            attribute(&tool["events"][0], "tool_name")["stringValue"],
            "exec_command"
        );
        assert_eq!(
            attribute(request, "gen_ai.usage.input_tokens")["intValue"],
            "101"
        );
        assert_eq!(
            attribute(request, "gen_ai.usage.output_tokens")["intValue"],
            "11"
        );
        assert_eq!(
            attribute(request, "codex.sampling.duration_ns")["intValue"],
            "90"
        );
    }
}

#[test]
fn configured_manual_workers_use_the_same_relay() {
    let rig = Rig::new();
    rig.profiles(&[("review", "demo")]);
    fixture(&rig);
    for (lane, interaction) in [("build", "codex.exec"), ("review", "worker.interaction")] {
        let otlp = manual_worker(&rig, lane);
        let all = spans(&otlp, TRACE_PATH, PACKET);
        child_of(named(&all, interaction), named(&all, "cm.worker"));
        for request in otlp.requests() {
            assert_eq!(request.header("x-otel-test"), Some("runner-only-traces"));
            assert_scrubbed(&request);
        }
    }
}

fn explicit_codex(rig: &Rig, otlp: &StandIn, args: &[&str]) {
    let api = rig.basic(Vec::new()).serve();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, otlp);
    let out = command
        .args([
            "work",
            "--lane",
            "build",
            "--launch",
            "manual",
            "--card",
            "work",
            "--lanes",
            LANES,
            "--settings",
            "settings.toml",
            "--",
            "codex",
            "exec",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
}

#[test]
fn codex_overrides_exporters_and_helper_after_stdin() {
    let rig = Rig::new();
    common::executable(&rig.path("bin/codex"), WORKER);
    let otlp = collector();
    let other = collector();
    let exporter = format!(
        r#"{{otlp-http={{endpoint="{}/v1/traces",protocol="json"}}}}"#,
        other.url
    );
    explicit_codex(
        &rig,
        &otlp,
        &[
            "-",
            "-c",
            &format!("otel.trace_exporter={exporter}"),
            "-c",
            &format!("otel.exporter={exporter}"),
            "-c",
            &format!("otel.metrics_exporter={exporter}"),
            "-c",
            r#"otel.headers_helper="exit 1""#,
        ],
    );
    assert!(other.requests().is_empty());
    let all = spans(&otlp, TRACE_PATH, PACKET);
    child_of(named(&all, "codex.exec"), named(&all, "cm.worker"));
}

#[test]
fn codex_json_survives_an_inherited_protobuf_content_type() {
    let rig = Rig::new();
    common::executable(&rig.path("bin/codex"), WORKER);
    let otlp = collector();
    let other = collector();
    create(&rig.path("codex"));
    fs::write(
        rig.path("codex/config.toml"),
        format!(
            r#"
[otel.trace_exporter.otlp-http]
endpoint = "{}/v1/traces"
protocol = "binary"
headers = {{ "content-type" = "application/x-protobuf" }}
"#,
            other.url
        ),
    )
    .unwrap();
    explicit_codex(&rig, &otlp, &["--", "-"]);
    assert!(other.requests().is_empty());
    let all = spans(&otlp, TRACE_PATH, PACKET);
    child_of(named(&all, "codex.exec"), named(&all, "cm.worker"));
}

#[test]
fn codex_matches_grpc_in_attached_and_separate_profiles() {
    for args in [
        &["-ptest"][..],
        &["-p=test"],
        &["-p", "test"],
        &["--profile=test"],
        &["--profile", "test", "--", "--ignore-user-config"],
    ] {
        let rig = Rig::new();
        create(&rig.path("codex"));
        fs::write(
            rig.path("codex/test.config.toml"),
            r#"
[otel.trace_exporter.otlp-grpc]
endpoint = "http://127.0.0.1:1"
"#,
        )
        .unwrap();
        tool(
            &rig.path("bin"),
            "codex",
            r#"
cat > packet-seen
printf '%s\n' "$@" > "$HOME/args"
echo '{"ask":"finished"}' > .cm/result.json
"#,
        );
        explicit_codex(&rig, &collector(), args);
        let actual = fs::read_to_string(rig.path("home/args")).unwrap();
        if args.contains(&"--") {
            assert!(actual.ends_with("--\n--ignore-user-config\n"));
        }
        assert!(
            actual.contains("otel.trace_exporter={otlp-grpc="),
            "{args:?}: {actual}"
        );
    }
}

#[test]
fn managed_claude_endpoint_wins_without_runner_credentials() {
    let rig = Rig::new();
    rig.profiles(&[("review", "demo")]);
    fixture(&rig);
    let api = rig.basic(vec![lane("review", &["work"], 1, 0)]).serve();
    let otlp = collector();
    let managed = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    command
        .env("MANAGED_ENDPOINT", &managed.url)
        .env("OTEL_EXPORTER_OTLP_HEADERS", "x-common=runner-only-common")
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "x-traces=runner-only-traces",
        );
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let interactions = spans(&managed, "/v1/traces", PACKET);
    named(&interactions, "worker.interaction");
    for request in managed.requests() {
        assert!(request.header("x-common").is_none());
        assert!(request.header("x-traces").is_none());
    }
    assert!(
        spans(&otlp, TRACE_PATH, PACKET)
            .iter()
            .all(|span| span["name"] != "worker.interaction")
    );
}

#[test]
fn a_hand_claim_attributes_the_start_to_the_card_the_api_returns() {
    let rig = Rig::new();
    let api = rig.basic(Vec::new());
    let base = api.base.clone();
    for (actual, kind) in [
        (Some("parent~child"), "work"),
        (Some("parent~child~bug~1~review~2"), "review"),
        (Some("parent~child~review~2~bug~1"), "bug"),
        (None, "work"),
    ] {
        let api = StandIn::start({
            let base = base.clone();
            move |req, _| {
                if req.path.ends_with("/claims") {
                    let mut reply = claimed(req, &base);
                    return match actual {
                        Some(card) => {
                            reply["card"] = json!(card);
                            reply["card_kind"] = json!(kind);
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
        assert_eq!(
            all.iter().filter(|s| s["name"] == "cm.api").count(),
            api.requests().len()
        );
        if actual.is_none() {
            assert!(launch_spans(&all).is_empty());
            continue;
        }
        assert_eq!(launch_spans(&all).len(), 2);
        let start = named(&all, "cm.start");
        let claim = named(&all, "cm.claim");
        for span in [start, claim] {
            assert_eq!(attribute(span, "cm.launch_id")["stringValue"], launch);
            assert_eq!(
                attribute(span, "cm.requested_card")["stringValue"],
                "parent"
            );
            assert_eq!(attribute(span, "cm.card")["stringValue"], json!(actual));
            assert_eq!(
                attribute(span, "cm.work_card")["stringValue"],
                "parent~child"
            );
        }
        assert_eq!(attribute(claim, "cm.outcome")["stringValue"], "claimed");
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

/// Builds and submits one card, with the first try of each write refused.
fn submit_through_retries(prepare: impl FnOnce(&mut Command)) -> StandIn {
    let rig = Rig::new();
    fixture(&rig);
    tool(&rig.path("bin"), "gh", &format!("{REST}{OPENS_ONE}"));
    let state = rig.basic(vec![lane("build", &["item"], 1, 0)]);
    let failed = RefCell::new(BTreeSet::new());
    let api = StandIn::start(move |req, _| {
        let route = req.path.rsplit('/').next().unwrap();
        if ["starts", "claims", "result"].contains(&route)
            && failed.borrow_mut().insert(route.to_owned())
        {
            return (503, problem("unavailable", "send it again"));
        }
        if route == "claims" {
            let mut reply = claimed(req, &state.base);
            reply["packet"] = json!(format!("{PACKET} stage work"));
            return (200, reply.to_string());
        }
        state.answer(req)
    });
    let mut command = rig.cmd(&api);
    prepare(&mut command);
    let runner = rig.run_with(command, "1");
    calls(&api, "/result", 2);
    // The worker's last span is exported as it exits.
    until(|| {
        let launch = requests(&api, "/claims")[0].json()["launch"].clone();
        let log = rig.path(&format!("logs/build/{}.log", launch.as_str().unwrap()));
        let log = fs::File::open(log).unwrap();
        log.try_lock().is_ok().then_some(())
    });
    runner.stop();
    api
}

/// A pass can retry demand. Its attempts and subsequent reads share a parent,
/// even when the loop inherited a single trace.
fn check_passes<'a>(api: &StandIn, all: &'a [Value]) -> Vec<&'a Value> {
    let passes: Vec<_> = all.iter().filter(|s| s["name"] == "cm.pass").collect();
    assert!(!passes.is_empty());
    let mut ids = BTreeSet::new();
    let mut reads = BTreeSet::new();
    for request in api.requests() {
        let attempt = api_span(&request, all);
        assert!(ids.insert(attempt["spanId"].as_str().unwrap()));
        let path = request.path.split('?').next().unwrap();
        if matches!(path, DEMAND | EVENTS | BOARD | "/health") {
            let id = attempt["parentSpanId"].as_str().unwrap();
            let pass = passes.iter().find(|p| p["spanId"] == id).unwrap();
            child_of(attempt, pass);
            if matches!(path, DEMAND | EVENTS) {
                reads.insert(id);
            }
        }
        assert!(
            !attribute(attempt, "http.route")["stringValue"]
                .as_str()
                .unwrap()
                .contains('?')
        );
    }
    // Stop can cancel the last facts call or idle wait after its span opens but before
    // the stand-in receives it. Every other API span must have a request.
    let mut unmatched = all
        .iter()
        .filter(|s| s["name"] == "cm.api" && !ids.remove(s["spanId"].as_str().unwrap()));
    if let Some(span) = unmatched.next() {
        assert!(matches!(
            attribute(span, "http.route")["stringValue"].as_str(),
            Some("/v1/epochs/{epoch}/facts" | "/v1/epochs/{epoch}/events/wait")
        ));
        assert!(attribute(span, "http.response.status_code").is_null());
        assert!(unmatched.next().is_none());
    }
    assert!(ids.is_empty());
    assert_eq!(passes.len(), reads.len());
    for pass in &passes {
        assert_eq!(attribute(pass, "cm.epoch")["stringValue"], "demo");
    }
    passes
}

#[test]
fn every_api_request_carries_the_span_it_was_made_in() {
    for state in [None, Some("fixture=parent")] {
        let otlp = collector();
        let api = submit_through_retries(|command| {
            with_collector(command, &otlp);
            if let Some(state) = state {
                command
                    .env("TRACEPARENT", TRACEPARENT)
                    .env("TRACESTATE", state);
            }
        });
        let all = spans(&otlp, TRACE_PATH, PACKET);
        let start = named(&all, "cm.start");
        for (route, name) in [
            ("/starts", "cm.start"),
            ("/claims", "cm.claim"),
            ("/result", "cm.submit"),
        ] {
            let span = named(&all, name);
            assert_eq!(span["traceId"], start["traceId"]);
            let sent = requests(&api, route);
            assert_eq!(sent.len(), 2, "{route}");
            for (request, status) in sent.iter().zip(["503", "200"]) {
                let attempt = api_span(request, &all);
                child_of(attempt, span);
                assert_eq!(
                    attribute(attempt, "http.response.status_code")["intValue"],
                    status
                );
                assert_eq!(attempt["status"]["code"] == 2, status == "503");
                assert!(attribute(attempt, "error.type").is_null());
                if route == "/starts" {
                    assert_eq!(
                        attribute(attempt, "http.route")["stringValue"],
                        "/v1/epochs/{epoch}/lanes/{lane}/starts"
                    );
                }
            }
        }
        let passes = check_passes(&api, &all);
        for pass in passes {
            assert_eq!(pass["traceId"] == start["traceId"], state.is_some());
            if state.is_some() {
                assert_eq!(pass["parentSpanId"], "00f067aa0ba902b7");
            }
        }
        for request in api.requests() {
            assert_eq!(request.header("tracestate"), state, "{}", request.path);
        }
        otlp.requests().iter().for_each(untraced);
    }
}

#[test]
fn api_requests_carry_no_trace_with_tracing_off() {
    let otlp = collector();
    let api = submit_through_retries(|command| {
        with_collector(command, &otlp);
        command
            .env("OTEL_TRACES_EXPORTER", "none")
            .env("TRACEPARENT", TRACEPARENT)
            .env("TRACESTATE", "fixture=parent");
    });
    api.requests().iter().for_each(untraced);
    assert!(otlp.requests().is_empty());
}

#[test]
fn a_claim_sent_again_with_a_base_stays_in_its_span() {
    let rig = Rig::new();
    let origin = rig.path("origin.git");
    repositories::settings(&rig, &format!("\"o/r\" = {origin:?}"));
    let state = rig.basic(vec![lane("build", &["work"], 1, 0)]);
    let work = repositories::filed(&rig, "work", "o/r");
    let api = StandIn::start(move |req, _| {
        if req.path == "/v1/epochs/demo/cards/work" {
            return (200, work.clone());
        }
        if !req.path.ends_with("/claims") {
            return state.answer(req);
        }
        match req.json().get("base") {
            None => (409, problem("no_base", "need a client base")),
            Some(_) => (200, claimed(req, &state.base).to_string()),
        }
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let all = until(|| {
        let all = spans(&otlp, TRACE_PATH, PACKET);
        (launch_spans(&all).len() >= 4).then_some(all)
    });
    let sent = requests(&api, "/claims");
    assert_eq!(sent.len(), 2);
    assert_ne!(sent[0].header("traceparent"), sent[1].header("traceparent"));
    for request in &sent {
        sent_in(request, &all, named(&all, "cm.claim"));
    }
    // Reading the repository for the clone is outside either claim attempt.
    let reads = requests(&api, "/cards/work");
    sent_in(reads.last().unwrap(), &all, named(&all, "cm.start"));
}

const SHOW: [&str; 4] = ["card", "show", "--card", "path-marker"];

#[test]
fn card_show_forwards_only_a_valid_enabled_trace_without_a_collector() {
    let rig = Rig::new();
    let api = StandIn::start(|_, _| (404, problem("no_such_card", "not here")));
    for (parent, state, off) in [
        (TRACEPARENT, None, None),
        (TRACEPARENT, Some("test=state"), None),
        ("invalid", Some("test=state"), None),
        (
            TRACEPARENT,
            Some("test=state"),
            Some(("OTEL_TRACES_EXPORTER", "none")),
        ),
        (
            TRACEPARENT,
            Some("test=state"),
            Some(("OTEL_SDK_DISABLED", "true")),
        ),
    ] {
        let mut command = rig.cmd(&api);
        command.env("TRACEPARENT", parent);
        if let Some(state) = state {
            command.env("TRACESTATE", state);
        }
        if let Some((key, value)) = off {
            command.env(key, value);
        }
        let out = command.args(SHOW).output().unwrap();
        assert!(text(&out).1.contains("no_such_card"), "{:?}", text(&out));
        let request = api.requests().pop().unwrap();
        if off.is_some() || parent == "invalid" {
            untraced(&request);
        } else {
            assert_eq!(request.header("traceparent"), Some(parent));
            assert_eq!(request.header("tracestate"), state);
        }
    }

    let elsewhere = collector();
    let to = elsewhere.url.clone();
    let redirect = StandIn::start_with(move |_, _| Reply::<String>::Redirect(307, to.clone()));
    let out = rig
        .cmd(&redirect)
        .env("TRACEPARENT", TRACEPARENT)
        .args(SHOW)
        .output()
        .unwrap();
    assert!(text(&out).1.contains("status 307"), "{:?}", text(&out));
    assert_eq!(
        redirect.requests()[0].header("traceparent"),
        Some(TRACEPARENT)
    );
    assert!(elsewhere.requests().is_empty());
}

#[test]
fn card_show_traces_the_route_and_size_without_the_path_headers_or_text() {
    let rig = Rig::new();
    let token = fs::read_to_string(rig.path("tokens/demo/@read.jwt")).unwrap();
    let mut view: Value =
        serde_json::from_str(&repositories::filed(&rig, "path-marker", "o/r")).unwrap();
    view["detail"]["notes"] =
        json!([{"generation":1, "note":"text-marker", "actor":"worker", "at":120}]);
    let body = view.to_string();
    let size = body.len().to_string();
    let api = StandIn::start(move |_, _| (200, body.clone()));
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let out = command
        .env("CODEX_THREAD_ID", "session-marker")
        .args(SHOW)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let request = &api.requests()[0];
    assert!(request.path.ends_with("/cards/path-marker"));
    assert!(request.header("authorization") == Some(&format!("Bearer {token}")));
    assert!(
        otlp.requests()
            .iter()
            .all(|req| !std::str::from_utf8(&req.body).unwrap().contains(&token))
    );
    assert_eq!(request.header("cm-session"), Some("session-marker"));
    let all = spans(&otlp, TRACE_PATH, "-marker");
    assert_eq!(all.len(), 1);
    let call = api_span(request, &all);
    assert_eq!(
        attribute(call, "http.route")["stringValue"],
        "/v1/epochs/{epoch}/cards/{card}"
    );
    assert_eq!(attribute(call, "http.response.body.size")["intValue"], size);
}

#[test]
fn a_raw_read_forwards_the_original_trace_flags() {
    let rig = Rig::new();
    let api = StandIn::start(|_, _| (200, DOCUMENT));
    let parent = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-03";
    let out = rig
        .cmd(&api)
        .env("TRACEPARENT", parent)
        .args(["api", "check"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests()[0].header("traceparent"), Some(parent));
}

#[test]
fn raw_reads_trace_their_fixed_routes_and_refusals() {
    let rig = Rig::new();
    for (args, path) in [
        (&["api", "check"][..], "/openapi.json"),
        (&["upgrade"][..], "/health"),
    ] {
        let api = StandIn::start(|_, _| (403, PACKET));
        let otlp = collector();
        let mut command = rig.cmd(&api);
        with_collector(&mut command, &otlp);
        let out = command.args(args).output().unwrap();
        assert!(text(&out).1.contains("403"), "{:?}", text(&out));
        let all = spans(&otlp, TRACE_PATH, PACKET);
        assert_eq!(all.len(), 1);
        let call = api_span(&api.requests()[0], &all);
        assert_eq!(attribute(call, "http.route")["stringValue"], path);
        assert_eq!(
            attribute(call, "http.response.status_code")["intValue"],
            "403"
        );
        assert_eq!(
            attribute(call, "http.response.body.size")["intValue"],
            PACKET.len().to_string()
        );
        assert_eq!(call["status"]["code"], 2);
    }
}

#[test]
fn the_runner_retries_cut_gzip_and_plain_events_as_body_read_failures() {
    let rig = Rig::new();
    for compressed in [false, true] {
        let state = rig.basic(vec![]);
        let first = Cell::new(true);
        let api = StandIn::start_with(move |req, _| {
            let (status, body) = state.answer(req);
            if events_read(req) && first.replace(false) {
                if !compressed {
                    return Reply::Truncated;
                }
                let mut short = gzip(&body);
                short.truncate(short.len() / 2);
                return Reply::Gzip(status, short);
            }
            Reply::Answer(status, body)
        });
        let otlp = collector();
        let mut command = rig.cmd(&api);
        with_collector(&mut command, &otlp);
        let out = command
            .args(["run", "--once", "--no-ship"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let reads = requests(&api, EVENTS);
        assert_eq!(reads.len(), 2);
        assert_eq!(reads[0].path, reads[1].path);
        let all = spans(&otlp, TRACE_PATH, PACKET);
        let failed = api_span(&reads[0], &all);
        assert_eq!(
            attribute(failed, "error.type")["stringValue"],
            "read response body"
        );
        assert!(attribute(failed, "http.response.body.size").is_null());
        for request in otlp.requests() {
            assert_eq!(request.header("accept-encoding"), None);
        }
    }
}

#[test]
fn an_unanswered_call_and_a_short_body_record_only_the_failure_category() {
    let rig = Rig::new();
    let short = StandIn::start_with(|_, _| Reply::<String>::Truncated);
    for (url, reason) in [
        ("http://127.0.0.1:1", "connect"),
        (&short.url, "read response body"),
    ] {
        let otlp = collector();
        let mut command = rig.cmd(&short);
        with_collector(&mut command, &otlp);
        let out = command.env("CM_API", url).args(SHOW).output().unwrap();
        assert!(!out.status.success());
        let all = spans(&otlp, TRACE_PATH, "path-marker");
        assert_eq!(all.len(), 1);
        let call = named(&all, "cm.api");
        assert_eq!(call["status"]["code"], 2);
        assert_eq!(attribute(call, "error.type")["stringValue"], reason);
        assert!(attribute(call, "http.response.body.size").is_null());
        let status = attribute(call, "http.response.status_code");
        if reason == "connect" {
            assert!(status.is_null());
        } else {
            assert_eq!(status["intValue"], "200");
        }
    }
}

#[test]
fn a_redirect_keeps_the_trace_only_within_the_api() {
    let rig = Rig::new();
    let elsewhere = StandIn::start(|_, _| (409, problem("nothing_claimable", "elsewhere")));
    let claim = |to: String, otlp: Option<&StandIn>| {
        let api = StandIn::start_with(move |req, _| {
            if req.path == "/moved" {
                (409, problem("nothing_claimable", "moved")).into()
            } else {
                Reply::Redirect(307, to.clone())
            }
        });
        let mut command = rig.cmd(&api);
        if let Some(otlp) = otlp {
            with_collector(&mut command, otlp);
        }
        let out = command
            .args(["claim", "--lane", "build", "--launch", "launch-1"])
            .output()
            .unwrap();
        (api.requests(), out)
    };
    let otlp = collector();

    let (sent, out) = claim("/moved".to_owned(), Some(&otlp));
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sent.len(), 2);
    assert!(sent[0].header("traceparent").is_some());
    assert_eq!(sent[0].header("traceparent"), sent[1].header("traceparent"));

    let (sent, out) = claim(elsewhere.url.clone(), Some(&otlp));
    assert!(!out.status.success());
    assert!(text(&out).1.contains("status 307"), "{:?}", text(&out));
    assert_eq!(sent.len(), 1);
    assert!(elsewhere.requests().is_empty());

    let (_, out) = claim(elsewhere.url.clone(), None);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(elsewhere.requests().len(), 1);
    untraced(&elsewhere.requests()[0]);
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
        (launch_spans(&all).len() >= 3).then_some(all)
    });
    assert_eq!(launch_spans(&all).len(), 3, "{all:#?}");
    let start = named(&all, "cm.start");
    assert_eq!(attribute(start, "cm.card")["stringValue"], "work-child");
    assert_eq!(attribute(start, "cm.requested_card")["stringValue"], "work");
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

fn check_idle(api: &StandIn, otlp: &StandIn) -> usize {
    let all = spans(otlp, TRACE_PATH, "private");
    let passes = check_passes(api, &all);
    assert!(launch_spans(&all).is_empty());
    for request in api.requests() {
        if !matches!(
            request.path.split('?').next(),
            Some(LOOP | FACTS | EVENTS_WAIT)
        ) && !request.path.ends_with("/starts")
        {
            let attempt = api_span(&request, &all);
            assert!(
                passes
                    .iter()
                    .any(|pass| pass["spanId"] == attempt["parentSpanId"]),
                "{}",
                request.path
            );
        }
    }
    passes.len()
}

#[test]
fn a_motorcade_traces_its_calls_without_a_standing_pass() {
    let rig = Rig::new();
    let state = rig.basic(Vec::new());
    let api = named::serve(move |req| match req.path.as_str() {
        "/health" => named::health("0.2.11"),
        BOARD => named::live(json!([])),
        _ => state.answer(req),
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    rig.run_with_args(command, "1", &["--card", "A"]).finish();
    assert!(!requests(&api, DEMAND).is_empty());
    let all = spans(&otlp, TRACE_PATH, "private");
    assert_eq!(all.len(), api.requests().len());
    for request in api.requests() {
        api_span(&request, &all);
    }
}

#[cfg(target_os = "linux")]
fn byte_count(span: &Value, key: &str) -> u64 {
    attribute(span, key)["intValue"]
        .as_str()
        .unwrap_or_else(|| panic!("missing {key} on {span}"))
        .parse()
        .unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn host_spans_arrive_while_the_first_pass_waits_for_demand() {
    let rig = Rig::new();
    let api = rig.basic(Vec::new()).serve();
    let release = api.hold(1, |r| r.path == DEMAND);
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    command
        .env("CM_TEST_HOST_MS", "100")
        .env("OTEL_BSP_SCHEDULE_DELAY", "25");
    let runner = rig.run_with(command, "60");
    calls(&api, DEMAND, 1);
    let hosts = until(|| {
        let all = spans(&otlp, TRACE_PATH, PACKET);
        assert!(all.iter().all(|s| s["name"] != "cm.pass"));
        let hosts: Vec<_> = all.into_iter().filter(|s| s["name"] == "cm.host").collect();
        (hosts.len() >= 3).then_some(hosts)
    });
    release.send(()).unwrap();
    runner.stop();
    let first = &hosts[0];
    assert_eq!(attribute(first, "cm.epoch")["stringValue"], "demo");
    assert!(attribute(first, "cm.load1")["doubleValue"].is_number());
    for key in [
        "cm.memory.available_bytes",
        "cm.disk.free_bytes",
        "cm.disk.total_bytes",
    ] {
        assert!(byte_count(first, key) > 0);
    }
    for resource in ["io", "cpu", "memory"] {
        if let Ok(text) = fs::read_to_string(format!("/proc/pressure/{resource}")) {
            for kind in ["some", "full"] {
                let key = format!("cm.pressure.{resource}.{kind}.avg60");
                assert_eq!(
                    attribute(first, &key)["doubleValue"].is_number(),
                    text.lines().any(|line| line.starts_with(kind)),
                    "{key}"
                );
            }
        }
    }
    let device = rig.path("state/cm/demo").metadata().unwrap().dev();
    let id = [
        libc::major(device).to_string(),
        libc::minor(device).to_string(),
    ];
    let listed = fs::read_to_string("/proc/diskstats").is_ok_and(|text| {
        text.lines()
            .any(|line| line.split_whitespace().take(2).eq(&id))
    });
    for (field, kind) in [
        ("read_bytes", "intValue"),
        ("write_bytes", "intValue"),
        ("wait_ms", "doubleValue"),
        ("queue", "doubleValue"),
    ] {
        let key = format!("cm.disk.{field}");
        assert!(attribute(first, &key).is_null());
        assert_eq!(!attribute(&hosts[1], &key)[kind].is_null(), listed, "{key}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn worker_counts_a_childs_synced_writes_only_on_its_own_attempt() {
    // Rig uses the binary's build directory when the temporary folder is on another device.
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "harness",
        r#"
set -e
cat > /dev/null
if [ ! -f .cm/data ]; then
    dd if=/dev/zero of=.cm/data bs=1000000 count=100 conv=fsync
    echo '{"type":"turn.failed","error":{"message":"Invalid prompt: your prompt was flagged as potentially violating our usage policy"}}'
else
    echo '{"ask":"finished"}' > .cm/result.json
fi
"#,
    );
    let api = rig.basic(vec![lane("build", &["work"], 1, 0)]).serve();
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let workers = until(|| {
        let workers: Vec<_> = spans(&otlp, TRACE_PATH, PACKET)
            .into_iter()
            .filter(|s| s["name"] == "cm.worker")
            .collect();
        (workers.len() == 2).then_some(workers)
    });
    let writes = |outcome: &str| {
        let worker = workers
            .iter()
            .find(|s| attribute(s, "cm.outcome")["stringValue"] == outcome)
            .unwrap();
        byte_count(worker, "cm.disk.read_bytes");
        byte_count(worker, "cm.disk.write_bytes")
    };
    assert!(writes("provider_refused") >= 100_000_000);
    assert!(writes("ask") < 100_000_000);
}

#[test]
fn cleanup_reads_belong_to_the_pass_that_started_the_sweep() {
    let otlp = collector();
    let read = cleanup_read(Some(&otlp));
    let all = spans(&otlp, TRACE_PATH, "private");
    sent_in(&read, &all, named(&all, "cm.pass"));
}

#[test]
fn cleanup_forwards_inherited_headers_without_a_collector() {
    let read = cleanup_read(None);
    assert_eq!(read.header("traceparent"), Some(TRACEPARENT));
    assert_eq!(read.header("tracestate"), Some("fixture=parent"));
}

fn cleanup_read(otlp: Option<&StandIn>) -> Request {
    let rig = cleanup::scene();
    let mut service = rig.basic(vec![]);
    cleanup::claim_clone(&rig, &mut service, "build", "done");
    let api = cleanup::serve(service);
    let mut command = rig.cmd(&api);
    if let Some(otlp) = otlp {
        with_collector(&mut command, otlp);
    }
    command
        .env("TRACEPARENT", TRACEPARENT)
        .env("TRACESTATE", "fixture=parent");
    let runner = rig.run_with(command, "60");
    let read = calls(&api, "/cards/done", 1).remove(0);
    cleanup::swept(&rig);
    runner.stop();
    read
}

#[test]
fn an_idle_loop_pass_traces_every_read() {
    let rig = Rig::new();
    let api = rig.basic(Vec::new()).serve();
    let _held = api.hold(1, |req| req.path.starts_with(EVENTS_WAIT));
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let runner = rig.run_with(command, "60");
    let wait = calls(&api, EVENTS_WAIT, 1);
    runner.stop();
    assert_eq!(requests(&api, DEMAND).len(), 1);
    assert_eq!(check_idle(&api, &otlp), 1);
    let all = spans(&otlp, TRACE_PATH, "private");
    let attempt = api_span(&wait[0], &all);
    assert!(attribute(attempt, "error.type").is_null(), "{attempt}");
    assert!(attribute(attempt, "http.response.status_code").is_null());
}

#[test]
fn interrupted_reads_export_the_idle_pass() {
    for path in [DEMAND, EVENTS, BOARD] {
        let rig = Rig::new();
        let api = rig.basic(vec![lane("build", &["work"], 1, 0)]);
        let api = StandIn::start(move |req, _| {
            if req.path != EVENTS && req.path.split('?').next() == Some(path) {
                return (503, problem("store", "private read failure"));
            }
            api.answer(req)
        });
        let nth = if path == EVENTS { 2 } else { 1 };
        let release = api.hold(nth, move |req| req.path.split('?').next() == Some(path));
        let otlp = collector();
        let mut command = rig.cmd(&api);
        with_collector(&mut command, &otlp);
        let runner = rig.run_with(command, "60");
        calls(&api, path, nth);
        runner.interrupt();
        release.send(()).unwrap();
        let stderr = text(&runner.finish()).1;
        assert_eq!(requests(&api, path).len(), nth + 1);
        assert_eq!(stderr.matches("Skipping starts").count(), 1, "{stderr}");
        assert!(requests(&api, "/health").is_empty());
        assert_eq!(check_idle(&api, &otlp), 1);
    }
}

#[test]
fn repeated_board_errors_print_once_and_trace_each_pass() {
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
    check_idle(&api, &otlp);
}

#[test]
fn failed_fault_filing_exports_the_idle_pass() {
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
    check_idle(&api, &otlp);
}

#[test]
fn a_refused_start_exports_only_the_pass_and_api_calls() {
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
    check_idle(&api, &otlp);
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
        fs::write(rig.path("codex/AGENTS.md"), "personal").unwrap();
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
            (launch_spans(&seen).len() >= 5).then_some(seen)
        });
        let starts = requests(&api, "/starts");
        let start = named(&seen, "cm.start");
        let launch = &attribute(start, "cm.launch_id")["stringValue"];
        assert_eq!(starts.len(), if crash { 2 } else { 1 });
        assert!(starts.iter().all(|req| req.json()["launch"] == *launch));
        let work = named(&seen, "cm.worker");
        let tree = worker_tree(&rig, "build", launch.as_str().unwrap());
        assert_closed(&tree);
        assert!(!tree.join("personal").exists());
        assert!(work["traceState"].as_str().unwrap_or("").is_empty());
        if crash {
            prior = Some((launch.clone(), start["traceId"].clone()));
            assert_eq!(work["status"]["code"], 2);
            assert_eq!(
                attribute(work, "error.type")["stringValue"],
                "worker_failed"
            );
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
        ("review", ["claude-model-b", "low"]),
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
            .env("OTEL_EXPORTER_OTLP_HEADERS", "x-common=runner-only-common")
            .env("OTEL_EXPORTER_OTLP_LOGS_HEADERS", "x-logs=runner-only-logs")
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
        assert!(
            env.as_object()
                .unwrap()
                .keys()
                .all(|key| !key.starts_with("OTEL_EXPORTER_"))
        );
        assert_eq!(env["OTEL_TRACES_EXPORTER"], "none");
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
    assert_eq!(
        attribute(&claim, "cm.outcome")["stringValue"],
        "claim_closed"
    );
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
    sent_in(&api.requests()[0], &all, span);
    assert_eq!(span["status"]["code"], 2);
    assert_eq!(attribute(span, "cm.launch_id")["stringValue"], "launch-1");
    assert_eq!(attribute(span, "cm.lane")["stringValue"], "build");
    assert_eq!(attribute(span, "cm.card")["stringValue"], "parent~child");
    assert_eq!(
        attribute(span, "cm.work_card")["stringValue"],
        "parent~child"
    );
    span.clone()
}

#[test]
fn hand_submissions_and_asks_recover_the_launch_and_receipt_card() {
    check_hand_report("submit", "cm.submit", ["--commit", &"1".repeat(40)]);
    check_hand_report("ask", "cm.ask", ["--reason", PACKET]);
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
    let (piece, kind, work) = match command {
        "verdict" => ("parent~child~review~1", "review", "parent~child"),
        "release" | "submit" => ("parent~child~2", "work", "parent~child~2"),
        _ => ("parent~child", "work", "parent~child"),
    };
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut reply = claimed(req, &state.base);
            reply["claim"] = json!("opaque-id");
            reply["card"] = json!(piece);
            reply["card_kind"] = json!(kind);
            return (200, reply.to_string());
        }
        let receipt = if req.path.ends_with("/asks") {
            json!({"kind":"asked", "card":piece, "bug":"another"})
        } else if req.path.ends_with("/result") && req.json()["kind"] == "submission" {
            json!({"kind":"submitted", "card":piece, "submission":1})
        } else if req.path.ends_with("/result") {
            json!({"kind":"judged", "card":piece, "verdict":"accept"})
        } else if req.path.ends_with("/release") {
            json!({"kind":"released", "card":piece})
        } else {
            return state.answer(req);
        };
        (
            200,
            json!({"repeated":false, "receipt":receipt, "opened":[]}).to_string(),
        )
    });
    let otlp = collector();
    let run = |collector: &StandIn, args: &[&str]| {
        let mut cmd = rig.cmd(&api);
        with_collector(&mut cmd, collector);
        let out = cmd.args(args).output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        out
    };
    run(
        &otlp,
        &[
            "claim", "--lane", "build", "--card", "parent", "--base", &base,
        ],
    );
    let report_args = [
        command,
        "--lane",
        "build",
        "--claim",
        "opaque-id",
        args[0],
        args[1],
    ];
    run(&otlp, &report_args);
    let launch = requests(&api, "/starts")[0].json()["launch"].clone();
    let all = spans(&otlp, TRACE_PATH, PACKET);
    let report = named(&all, span);
    assert_eq!(attribute(report, "cm.launch_id")["stringValue"], launch);
    for span in launch_spans(&all) {
        assert_eq!(attribute(span, "cm.card")["stringValue"], piece);
        assert_eq!(attribute(span, "cm.work_card")["stringValue"], work);
    }
    if command == "submit" {
        assert_eq!(attribute(report, "cm.commit")["stringValue"], args[1]);
        assert!(attribute(report, "cm.pull").is_null());
    }
    assert!(!all.iter().any(|s| s.to_string().contains("opaque-id")));

    // Keep only the launch and kind. An unreadable record cannot prevent
    // the report. Without a launch there is no attributable trace.
    let mut entries = fs::read_dir(rig.path("state/cm/demo/trace-launches")).unwrap();
    let record = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    assert!(!record.to_str().unwrap().contains("opaque-id"));
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(&record).unwrap()).unwrap(),
        json!({"launch":launch, "card_kind":kind})
    );
    if matches!(command, "verdict" | "submit") {
        // Earlier versions kept just the launch. The receipt and report
        // still distinguish submissions from gate verdicts.
        fs::write(&record, launch.to_string()).unwrap();
        let retry = collector();
        run(&retry, &report_args);
        let all = spans(&retry, TRACE_PATH, PACKET);
        assert_eq!(
            attribute(named(&all, span), "cm.work_card")["stringValue"],
            work
        );
    }
    fs::write(record, "{").unwrap();
    let retry = collector();
    let out = run(&retry, &report_args);
    assert!(text(&out).1.contains("could not recover the trace launch"));
    let all = spans(&retry, TRACE_PATH, PACKET);
    named(&all, "cm.api");
    assert_eq!(all.len(), 1);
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
            rig.lane_settings("review", "")
        ));
    }
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
cat > packet-seen
{CLAUDE_COMMAND}
printf '{{"verdict":"accept","findings":[],"blocked":null}}' > .cm/result.json
"#
        ),
    );
    let work = "work~child~2";
    let piece = if case == "verdict" {
        "work~child~2~review~1"
    } else {
        work
    };
    let state = rig.basic(vec![lane("review", &["work"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let reply = match case {
                "setup" => repositories::reply(
                    piece,
                    "work",
                    Some(repositories::target("work", "a/x")),
                    None,
                ),
                "verdict" => repositories::reply(
                    piece,
                    "review",
                    Some(repositories::target("work", "o/r")),
                    Some(&state.base),
                ),
                _ => {
                    let mut reply = claimed(req, &state.base);
                    reply["card"] = json!(piece);
                    reply
                }
            };
            return (200, reply.to_string());
        }
        if req.path.ends_with("/release") || req.path.ends_with("/result") {
            return (503, problem("unavailable", PACKET));
        }
        if case == "verdict"
            && let Some(card) = state.reviewed(req)
        {
            return card;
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
    let original_spans = until(|| {
        let all = spans(&otlp, TRACE_PATH, PACKET);
        (all.iter().any(|s| s["name"] == span)
            && (case == "setup" || all.iter().any(|s| s["name"] == "cm.worker")))
        .then_some(all)
    });
    let failed = named(&original_spans, span);
    assert_eq!(failed["status"]["code"], 2);
    assert_eq!(
        attribute(failed, "error.type")["stringValue"],
        "report_failed"
    );
    if case == "verdict" {
        assert_eq!(
            attribute(named(&original_spans, "cm.worker"), "error.type")["stringValue"],
            "report_failed"
        );
    }
    let up = StandIn::start(move |req, _| {
        let receipt = if req.path.ends_with("/result") {
            json!({"kind":"judged", "card":piece, "verdict":"accept"})
        } else {
            json!({"kind":"released", "card":piece})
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
    // A resend runs later in another process and continues the kept trace.
    sent_in(&original[0], &original_spans, failed);
    sent_in(&resent[0], &all, named(&all, span));
    child_of(named(&all, span), failed);
    for report in [failed, named(&all, span)] {
        for (key, value) in [
            ("cm.epoch", "demo"),
            ("cm.work_card", work),
            ("cm.account", "claude:demo"),
            ("cm.launch_id", launch),
            ("cm.lane", "review"),
            ("cm.card", piece),
        ] {
            assert_eq!(attribute(report, key)["stringValue"], value, "{case} {key}");
        }
    }
}

#[test]
fn one_work_card_links_preflight_build_and_review_across_loop_restarts() {
    let rig = Rig::new();
    fixture(&rig);
    tool(&rig.path("bin"), "gh", &format!("{REST}{OPENS_ONE}"));
    let otlp = collector();
    for (lane_name, kind, piece) in [
        ("pre", "preflight", "item~child~pre~1"),
        ("build", "work", "item~child"),
        ("review", "review", "item~child~review-gpt~1"),
    ] {
        rig.configure(&[(lane_name, "codex-exec", "model-a", "high")]);
        rig.settings(&[default_harnesses(), rig.lane_settings(lane_name, "")].concat());
        let state = rig.basic(vec![lane(lane_name, &["item"], 1, 0)]);
        let judged = (kind == "review").then(|| {
            sh(
                &rig.path("origin.git"),
                &["rev-parse", "refs/heads/card/demo/item"],
            )
        });
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/claims") {
                let mut reply = if kind == "work" {
                    claimed(req, &state.base)
                } else {
                    repositories::reply(
                        piece,
                        kind,
                        Some(repositories::target("item", "o/r")),
                        judged.as_deref(),
                    )
                };
                reply["card"] = json!(piece);
                if kind == "preflight" {
                    reply["target"]["base"] = json!({"from":"client","commit":state.base});
                }
                reply["packet"] = json!(format!("{PACKET} stage {kind}"));
                return (200, reply.to_string());
            }
            if req.path.ends_with("/result") && kind != "work" {
                return (200, json!({"repeated": false, "receipt":{"kind":"judged","card":piece,"verdict":"accept"},"opened":[]}).to_string());
            }
            if kind == "review"
                && let Some(card) = state.reviewed(req)
            {
                return card;
            }
            state.answer(req)
        });
        let mut command = rig.cmd(&api);
        with_collector(&mut command, &otlp);
        command.env(
            "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
            "x-otel-test=runner-only-traces",
        );
        let runner = rig.run_with(command, "60");
        let claim = calls(&api, "/claims", 1)[0].json();
        let launch = &claim["launch"];
        let mine = until(|| {
            let mine: Vec<_> = spans(&otlp, TRACE_PATH, PACKET)
                .into_iter()
                .filter(|span| attribute(span, "cm.launch_id")["stringValue"] == *launch)
                .collect();
            assert!(
                requests(&api, "/release").is_empty(),
                "{kind}: {:?}",
                requests(&api, "/release")[0].json()
            );
            (mine.len() >= 5).then_some(mine)
        });
        runner.stop();
        assert_eq!(mine.len(), 5);
        for span in &mine {
            assert_eq!(attribute(span, "cm.card")["stringValue"], piece);
            assert_eq!(attribute(span, "cm.lane")["stringValue"], lane_name);
        }
        let worker = named(&mine, "cm.worker");
        child_of(named(&mine, "codex.exec"), worker);
        assert_eq!(
            attribute(worker, "gen_ai.request.model")["stringValue"],
            "model-a"
        );
        assert_eq!(attribute(worker, "cm.effort")["stringValue"], "high");
        assert_eq!(attribute(worker, "cm.harness")["stringValue"], "codex-exec");
        assert_eq!(attribute(worker, "cm.cost_usd")["doubleValue"], 0.000062);
        let ending = if kind == "work" { "submit" } else { "verdict" };
        assert_eq!(
            attribute(worker, "cm.outcome")["stringValue"],
            ending,
            "{mine:#?}"
        );
        let report = named(&mine, &format!("cm.{ending}"));
        child_of(report, worker);
        assert_eq!(attribute(report, "cm.outcome")["stringValue"], "sent");
        let sent = requests(&api, "/result")[0].json();
        if kind == "work" {
            let revision = &sent["revision"];
            assert_eq!(
                attribute(report, "cm.pull")["stringValue"],
                "https://forge.example.invalid/o/r/pull/1"
            );
            assert_eq!(
                attribute(report, "cm.commit")["stringValue"],
                revision["head"]
            );
        } else {
            assert_eq!(attribute(report, "cm.verdict")["stringValue"], "accept");
        }
    }
    let all = spans(&otlp, TRACE_PATH, PACKET);
    let launches = launch_spans(&all);
    assert_eq!(launches.len(), 15);
    for span in launches {
        assert_eq!(attribute(span, "cm.work_card")["stringValue"], "item~child");
        assert_eq!(attribute(span, "cm.epoch")["stringValue"], "demo");
    }
    for request in otlp.requests() {
        assert_eq!(request.header("x-otel-test"), Some("runner-only-traces"));
    }
}

#[test]
fn unusable_results_fail_the_worker_even_after_a_successful_release() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "harness",
        r#"
case "$(cat)" in
    invalid_result) echo '{"private":"unusable sentinel"}' > .cm/result.json ;;
    missing_result) exit 0 ;;
    preparation_failed) echo '{"verdict":"conflict","findings":[],"blocked":null}' > .cm/result.json ;;
    blocked) echo '{"verdict":"fix","findings":[],"blocked":"unusable sentinel"}' > .cm/result.json ;;
    provider_refused) echo '{"type":"turn.failed","error":{"message":"Invalid prompt: your prompt was flagged as potentially violating our usage policy"}}' ;;
esac
"#,
    );
    let cases = [
        "missing_result",
        "invalid_result",
        "blocked",
        "preparation_failed",
        "provider_refused",
    ];
    let state = rig.basic(vec![lane("build", &cases, 5, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut claim = claimed(req, &state.base);
            let card = claim["card"].as_str().unwrap();
            if matches!(card, "blocked" | "preparation_failed") {
                let target = repositories::target(card, "o/r");
                claim = repositories::reply(card, "review", Some(target), Some(&state.base));
            }
            claim["packet"] = claim["card"].clone();
            return (200, claim.to_string());
        }
        state.reviewed(req).unwrap_or_else(|| state.answer(req))
    });
    let otlp = collector();
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &otlp);
    let runner = rig.run_with(command, "60");
    calls(&api, "/release", 4);
    calls(&api, "/asks", 1);
    runner.stop();
    let all = until(|| {
        let all = spans(&otlp, TRACE_PATH, "unusable sentinel");
        (all.iter().filter(|s| s["name"] == "cm.worker").count() >= 6).then_some(all)
    });
    for case in cases {
        let mine: Vec<_> = all
            .iter()
            .filter(|s| attribute(s, "cm.card")["stringValue"] == case)
            .cloned()
            .collect();
        let workers: Vec<_> = mine.iter().filter(|s| s["name"] == "cm.worker").collect();
        let retried = case == "provider_refused";
        assert_eq!(workers.len(), if retried { 2 } else { 1 });
        for worker in &workers {
            assert_eq!(worker["status"]["code"], 2);
            assert_eq!(attribute(worker, "cm.outcome")["stringValue"], case);
            assert_eq!(attribute(worker, "error.type")["stringValue"], case);
        }
        let report = named(&mine, if retried { "cm.ask" } else { "cm.release" });
        child_of(report, workers.last().unwrap());
        assert_eq!(attribute(report, "cm.outcome")["stringValue"], "sent");
    }
}

/// One review lane whose worker asks, with `extra` appended to the settings.
fn settings_rig(extra: &str) -> (Rig, StandIn) {
    let rig = Rig::new();
    rig.configure(&[("review", "claude-print", "claude-model-b", "low")]);
    create(&rig.path("home/.claude-blue"));
    rig.settings(
        &[
            default_harnesses(),
            rig.lane_settings("review", ""),
            extra.to_owned(),
        ]
        .concat(),
    );
    fixture(&rig);
    let api = rig.basic(vec![lane("review", &["work-1"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut claim = claimed(req, &api.base);
            claim["packet"] = json!(PACKET);
            (200, claim.to_string())
        } else {
            api.answer(req)
        }
    });
    (rig, api)
}

fn headers_file(rig: &Rig, text: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    // The harness fails if a value of its environment or argv holds `runner-only-`, so
    // neither the path nor the header reaches it.
    let path = rig.path("runner-only-headers");
    fs::write(&path, text).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn loop_exports_to_its_settings_endpoint_with_the_headers_file_and_no_otel_variables() {
    let otlp = collector();
    let (rig, api) = settings_rig(&format!(
        "\n[telemetry]\ntraces_endpoint = \"{}{TRACE_PATH}\"\nheaders_file = \"runner-only-headers\"\n",
        otlp.url
    ));
    headers_file(&rig, "x-otel-test=runner-only-from-file\n", 0o600);
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let bodies = until(|| {
        let bodies: Vec<String> = otlp
            .requests()
            .iter()
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .collect();
        let sent = |name| bodies.iter().any(|body| body.contains(name));
        (sent("cm.claim") && sent("cm.worker") && sent("worker.interaction")).then_some(bodies)
    });
    assert!(bodies.iter().all(|body| !body.contains(PACKET)));
    for request in otlp.requests() {
        assert_eq!(request.path, TRACE_PATH);
        assert_eq!(request.header("x-otel-test"), Some("runner-only-from-file"));
        assert_eq!(
            request.header("content-type"),
            Some("application/x-protobuf")
        );
        assert_scrubbed(&request);
    }
    assert!(requests(&api, "/claims")[0].header("traceparent").is_some());
    let launch = requests(&api, "/review/claims")[0].json()["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    let env = json_file(&worker_tree(&rig, "review", &launch), "trace-env.json");
    assert_eq!(env["OTEL_TRACES_EXPORTER"], "otlp");
    assert_eq!(env["CLAUDE_CODE_ENABLE_TELEMETRY"], "1");
    assert_eq!(env["OTEL_LOG_USER_PROMPTS"], "0");
}

#[test]
fn loop_without_otel_variables_or_telemetry_settings_sends_no_trace() {
    let (rig, api) = settings_rig("");
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    for request in api.requests() {
        untraced(&request);
    }
    let launch = requests(&api, "/review/claims")[0].json()["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    let env = json_file(&worker_tree(&rig, "review", &launch), "trace-env.json");
    assert_eq!(env, json!({}), "the harness's environment stays as it was");
}

#[test]
fn a_headers_file_too_open_or_with_a_bad_line_stops_the_loop_before_any_call() {
    let (rig, api) = settings_rig(
        "\n[telemetry]\ntraces_endpoint = \"http://127.0.0.1:1/v1/traces\"\nheaders_file = \"runner-only-headers\"\n",
    );
    headers_file(&rig, "Authorization=Basic secret-one\nsecret-two\n", 0o644);
    let out = rig.run(&api, "60").output();
    let (_, log) = text(&out);
    assert_eq!(out.status.code(), Some(1), "{log}");
    let refusal = log
        .split_once("cm: settings: settings.toml: [telemetry] headers_file /")
        .unwrap_or_else(|| panic!("{log}"))
        .1;
    assert!(
        refusal.starts_with(&format!(
            "{}: mode 0644 is wider than 0600, line 2: not Name=value\n",
            rig.path("runner-only-headers")
                .canonicalize()
                .unwrap()
                .display()
                .to_string()
                .trim_start_matches('/')
        )),
        "{log}"
    );
    assert!(!log.contains("secret"), "{log}");
    assert!(
        log.lines().next().unwrap().contains("cm run: start, cm "),
        "{log}"
    );
    assert!(api.requests().is_empty());
}

const HEADER_VARIABLES: [&str; 2] = [
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
];

fn run_with_separate_logs(endpoint: &str, protocol: &str, variable: &str) {
    let logs = collector();
    let (rig, api) = settings_rig(&format!(
        "\n[telemetry]\ntraces_endpoint = {endpoint:?}\nheaders_file = \"runner-only-headers\"\n"
    ));
    headers_file(&rig, "Authorization=runner-only-file\n", 0o600);
    let mut command = rig.cmd(&api);
    command
        .env("OTEL_EXPORTER_OTLP_LOGS_ENDPOINT", &logs.url)
        .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", protocol)
        .env(variable, "authorization=runner-only-env,x-env-only=other");
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    assert!(logs.requests().is_empty());
}

#[test]
fn settings_http_traces_ignore_environment_headers() {
    for (protocol, content_type) in [
        ("http/protobuf", "application/x-protobuf"),
        ("http/json", "application/json"),
    ] {
        for variable in HEADER_VARIABLES {
            let traces = collector();
            run_with_separate_logs(&format!("{}{TRACE_PATH}", traces.url), protocol, variable);
            let sent = until(|| {
                let sent = traces.requests();
                let includes = |name: &str| {
                    sent.iter()
                        .any(|r| String::from_utf8_lossy(&r.body).contains(name))
                };
                (includes("cm.worker") && includes("worker.interaction")).then_some(sent)
            });
            for request in sent {
                assert_eq!(request.path, TRACE_PATH);
                assert_eq!(request.header("content-type"), Some(content_type));
                assert_eq!(
                    request.header("authorization"),
                    Some("runner-only-file"),
                    "{protocol} {variable}"
                );
                assert_eq!(request.header("x-env-only"), None, "{protocol} {variable}");
            }
        }
    }
}

#[tokio::test]
async fn settings_grpc_traces_ignore_environment_headers() {
    for variable in HEADER_VARIABLES {
        let (addr, mut rx, server) = grpc_collector().await;
        tokio::task::spawn_blocking(move || {
            run_with_separate_logs(&format!("http://{addr}"), "grpc", variable);
        })
        .await
        .unwrap();
        let mut names = BTreeSet::new();
        while !names.contains("cm.worker") || !names.contains("worker.interaction") {
            let request = tokio::time::timeout(WAIT, rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                request.metadata().get("authorization").unwrap(),
                "runner-only-file",
                "{variable}"
            );
            assert!(request.metadata().get("x-env-only").is_none(), "{variable}");
            for group in request.into_inner().resource_spans {
                for scope in group.scope_spans {
                    names.extend(scope.spans.into_iter().map(|span| span.name));
                }
            }
        }
        server.abort();
    }
}

#[test]
fn invalid_settings_endpoint_still_disables_harness_logging() {
    let (rig, api) = settings_rig("\n[telemetry]\ntraces_endpoint = \"invalid\"\n");
    let runner = rig.run(&api, "60");
    let launch = calls(&api, "/claims", 1)[0].json()["launch"].clone();
    calls(&api, "/asks", 1);
    let (_, log) = text(&runner.stop());
    assert!(log.contains("OTLP traces disabled"), "{log}");
    let tree = worker_tree(&rig, "review", launch.as_str().unwrap());
    let env = json_file(&tree, "trace-env.json");
    assert_eq!(env["OTEL_LOG_USER_PROMPTS"], "0");
    assert_eq!(env["OTEL_LOGS_EXPORTER"], "none");
    assert_eq!(env["OTEL_TRACES_EXPORTER"], "none");
}

#[test]
fn an_environment_endpoint_uses_only_environment_headers() {
    let configured = collector();
    let override_collector = collector();
    let (rig, api) = settings_rig(&format!(
        "\n[telemetry]\ntraces_endpoint = \"{}{TRACE_PATH}\"\nheaders_file = \"runner-only-headers\"\n",
        configured.url
    ));
    headers_file(&rig, "x-file-only=runner-only-file\n", 0o600);
    let mut command = rig.cmd(&api);
    with_collector(&mut command, &override_collector);
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    until(|| {
        let sent = spans(&override_collector, TRACE_PATH, PACKET);
        let includes = |name: &str| sent.iter().any(|span| span["name"] == name);
        (includes("cm.worker") && includes("worker.interaction")).then_some(())
    });
    for request in override_collector.requests() {
        assert_eq!(request.header("x-otel-test"), Some("fixture"));
        assert_eq!(request.header("x-file-only"), None);
    }
    assert!(configured.requests().is_empty());
}
