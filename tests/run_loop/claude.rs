//! Claude's `stream-json` output, recorded from `claude` 2.1.346 and scrubbed, read into spans.

use super::*;
use common::telemetry::{attribute, child_of, collector, named, spans};

const TWO_CALLS: &str = include_str!("claude/two-calls.jsonl");
const SUBAGENT: &str = include_str!("claude/subagent.jsonl");
const TRACES: &str = "/v1/traces";
/// Every recorded command, description and answer has one of these.
const PRIVATE: [&str; 4] = ["echo", "no-such-file", "\"done\"", "scrubbed"];

struct Ran {
    spans: Vec<Value>,
    /// The path and body of the one report, with the ids that differ by run left out.
    report: (String, Value),
    spend: Value,
    run: Value,
    stdout: String,
    stderr: String,
}

/// `cm work` with a Claude harness that prints `output`, then runs `end`.
fn work(output: &str, end: &str, traced: bool) -> Ran {
    let rig = Rig::new();
    rig.profiles(&[("review", "demo")]);
    fs::write(rig.path("output"), output).unwrap();
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            "cat > /dev/null\ncat '{}'\n{end}",
            rig.path("output").display()
        ),
    );
    let api = rig.basic(Vec::new()).serve();
    let otlp = collector();
    let mut command = rig.cmd(&api);
    if traced {
        command
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json");
    }
    let out = command
        .args(["work", "--lane", "review", "--launch", "manual"])
        .args(["--card", "work", "--lanes", LANES])
        .args(["--settings", "settings.toml"])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    let sent = api.requests();
    let report = sent
        .iter()
        .filter(|request| request.path.ends_with("/asks") || request.path.ends_with("/release"))
        .collect::<Vec<_>>();
    assert_eq!(report.len(), 1, "{stderr}");
    let line = fs::read_to_string(rig.path("state/cm/spend.jsonl")).unwrap();
    let mut spend: Value = serde_json::from_str(&line).unwrap();
    assert!(spend.as_object_mut().unwrap().remove("ended_at").is_some());
    let run = sent
        .iter()
        .find(|r| r.path.ends_with("/runs"))
        .unwrap()
        .json();
    let delivery = spend.as_object_mut().unwrap().remove("delivery").unwrap();
    assert_eq!(run["id"], delivery["id"]);
    assert_eq!(run["record"], spend["record"]);
    assert_eq!(run["session"], spend["session_id"]);
    assert_eq!(run["shape"], spend["shape"]);
    // No two runs take the same time.
    let shape = spend["shape"].as_object_mut().unwrap();
    assert!(shape.remove("wall_ms").is_some());
    for request in otlp.requests() {
        let body = String::from_utf8(request.body).unwrap();
        for words in PRIVATE {
            assert!(!body.contains(words), "{words} in {body}");
        }
    }
    Ran {
        spans: spans(&otlp, TRACES, "command"),
        report: (report[0].path.clone(), report[0].json()),
        spend,
        run,
        stdout,
        stderr,
    }
}

const ASKS: &str = r#"printf '{"ask":"a question"}' > .cm/result.json"#;

fn assert_totals(ran: Ran, result: &Value, [input, read, write, output]: [u64; 4], inclusive: u64) {
    assert_eq!(ran.spend["record"], *result);
    assert_eq!(
        ran.spend["usage"],
        json!({"input_tokens":input, "cached_input_tokens":read,
            "cache_write_input_tokens":write, "output_tokens":output})
    );
    assert_eq!(
        ran.report.1["usage"],
        json!({"input_tokens":inclusive, "cached_input_tokens":read, "output_tokens":output})
    );
    assert_eq!(ran.run["input_tokens"], inclusive);
    assert_eq!(ran.run["cached_input_tokens"], read);
    assert_eq!(ran.run["cache_write_input_tokens"], write);
    assert_eq!(ran.run["output_tokens"], output);

    let worker = named(&ran.spans, "cm.worker");
    for (key, count) in [
        ("gen_ai.usage.input_tokens", inclusive),
        ("gen_ai.usage.cache_read.input_tokens", read),
        ("gen_ai.usage.cache_creation.input_tokens", write),
        ("gen_ai.usage.output_tokens", output),
    ] {
        assert_eq!(
            attribute(worker, key)["intValue"],
            count.to_string(),
            "{key}"
        );
    }
    let cost = &result["total_cost_usd"];
    assert_eq!(ran.spend["cost_usd"], *cost);
    assert_eq!(ran.run["cost_usd"], *cost);
    assert_eq!(attribute(worker, "cm.cost_usd")["doubleValue"], *cost);
}

#[test]
fn subagent_tokens_count_once_in_both_output_forms() {
    let last = SUBAGENT.lines().last().unwrap();
    let result = serde_json::from_str(last).unwrap();
    for output in [SUBAGENT, last] {
        assert_totals(
            work(output, ASKS, true),
            &result,
            [10, 118889, 55157, 1119],
            174056,
        );
    }
}

#[test]
fn a_result_uses_all_models_or_all_of_the_top_level_usage() {
    let mut result = json!({
        "type":"result", "result_index":1, "total_cost_usd":0.75,
        "usage":{"input_tokens":1, "cache_read_input_tokens":2,
            "cache_creation_input_tokens":3, "output_tokens":4},
        "modelUsage":{
            "A":{"inputTokens":2, "cacheReadInputTokens":3, "cacheCreationInputTokens":5, "outputTokens":7},
            "B":{"inputTokens":11, "cacheReadInputTokens":13, "cacheCreationInputTokens":17, "outputTokens":19}
        }
    });
    let check = |result: &Value, counts, inclusive| {
        assert_totals(
            work(&result.to_string(), ASKS, true),
            result,
            counts,
            inclusive,
        );
    };
    check(&result, [13, 16, 22, 26], 51);
    result["modelUsage"]["B"]
        .as_object_mut()
        .unwrap()
        .remove("cacheCreationInputTokens");
    check(&result, [1, 2, 3, 4], 6);
    result["modelUsage"] = json!({});
    check(&result, [1, 2, 3, 4], 6);
    result.as_object_mut().unwrap().remove("modelUsage");
    check(&result, [1, 2, 3, 4], 6);
}

/// Milliseconds after the recordings' shared minute, 2026-12-14T21:36Z.
fn at(span: &Value, key: &str) -> u64 {
    let nanos: u64 = span[key].as_str().unwrap().parse().unwrap();
    assert_eq!(nanos % 1_000_000, 0);
    nanos / 1_000_000 - 1_797_284_160_000
}

/// The spans of one name by start: start, end and the named attribute.
fn timeline<'a>(all: &'a [Value], name: &str, key: &str) -> Vec<(u64, u64, &'a str)> {
    let worker = named(all, "cm.worker");
    let mut found = Vec::new();
    for span in all.iter().filter(|span| span["name"] == name) {
        child_of(span, worker);
        for label in [
            "cm.epoch",
            "cm.card",
            "cm.work_card",
            "cm.launch_id",
            "cm.lane",
            "cm.account",
        ] {
            assert!(!attribute(worker, label).is_null(), "{label}");
            assert_eq!(attribute(span, label), attribute(worker, label), "{label}");
        }
        found.push((
            at(span, "startTimeUnixNano"),
            at(span, "endTimeUnixNano"),
            attribute(span, key)["stringValue"].as_str().unwrap_or(""),
        ));
    }
    found.sort_unstable();
    found
}

#[test]
fn a_recorded_stream_gives_its_spans_and_the_json_forms_report_and_spend() {
    let stream = work(TWO_CALLS, ASKS, true);
    let json = work(TWO_CALLS.lines().last().unwrap(), ASKS, true);
    assert_eq!(stream.report, json.report);
    assert_eq!(stream.spend, json.spend);
    assert_eq!(stream.spend["cost_usd"], 0.0060512000000000005);
    assert_eq!(stream.spend["usage"]["output_tokens"], 158);
    assert_eq!(
        stream.spend["record"],
        serde_json::from_str::<Value>(TWO_CALLS.lines().last().unwrap()).unwrap()
    );
    assert!(stream.stdout.contains(TWO_CALLS));

    let all = &stream.spans;
    assert_eq!(
        timeline(all, "cm.tool_call", "cm.outcome"),
        [(6353, 7420, "succeeded"), (8263, 8616, "tool_failed")]
    );
    assert_eq!(
        timeline(all, "cm.tool_call", "gen_ai.tool.name"),
        [(6353, 7420, "Bash"), (8263, 8616, "Bash")]
    );
    for span in all.iter().filter(|span| span["name"] == "cm.tool_call") {
        let failed = attribute(span, "cm.outcome")["stringValue"] == "tool_failed";
        assert_eq!(span["status"]["code"] == 2, failed, "{span:#?}");
        assert_eq!(!attribute(span, "error.type").is_null(), failed);
    }
    let model = "claude-haiku-5-5";
    let replies = timeline(all, "cm.model_reply", "gen_ai.response.model");
    assert_eq!(
        replies,
        [
            (5549, 6353, model),
            (7420, 8263, model),
            (8616, 9234, model)
        ]
    );
    assert_first_reply_usage(all);

    for name in ["cm.tool_call", "cm.model_reply"] {
        assert!(json.spans.iter().all(|span| span["name"] != name));
    }
}

fn assert_first_reply_usage(all: &[Value]) {
    let first = all
        .iter()
        .find(|span| span["name"] == "cm.model_reply" && at(span, "endTimeUnixNano") == 6353)
        .unwrap();
    for (key, count) in [
        ("gen_ai.usage.input_tokens", "37326"),
        ("gen_ai.usage.cache_read.input_tokens", "12048"),
        ("gen_ai.usage.cache_creation.input_tokens", "25276"),
    ] {
        assert_eq!(attribute(first, key)["intValue"], count, "{key}");
    }
    assert!(attribute(first, "gen_ai.usage.output_tokens").is_null());
}

fn limit_after(before: &str, parent: Option<&str>) -> Ran {
    let limit = refusals::CLAUDE;
    let result: Value = serde_json::from_str(limit).unwrap();
    let notice = json!({
        "type": "assistant",
        "timestamp": "2026-12-14T21:36:08.420Z",
        "parent_tool_use_id": parent,
        "message": {
            "id": "msg_limit",
            "model": "<synthetic>",
            "role": "assistant",
            "content": [{"type": "text", "text": result["result"]}],
            "usage": result["usage"]
        }
    });
    let output = format!("{before}\n{notice}\n{limit}");
    let on = work(&output, "exit 1", true);
    let off = work(&output, "exit 1", false);
    assert!(on.report.0.ends_with("/release"));
    assert_eq!(on.report, off.report);
    assert_eq!(on.spend, off.spend);
    on
}

#[test]
fn a_limit_notice_before_work_returns_the_card_without_a_reply() {
    let ran = limit_after(TWO_CALLS.lines().next().unwrap(), None);
    assert_eq!(ran.report.1["setup"], true);
    assert_eq!(
        ran.report.1["reason"],
        "claude:demo: Limit reached. Try later."
    );
    assert!(timeline(&ran.spans, "cm.model_reply", "gen_ai.response.model").is_empty());
}

#[test]
fn a_subagent_limit_notice_is_not_a_reply() {
    let ran = limit_after(TWO_CALLS.lines().next().unwrap(), Some("toolu_agent"));
    assert!(timeline(&ran.spans, "cm.model_reply", "cm.agent_call").is_empty());
}

#[test]
fn a_limit_notice_after_a_tool_keeps_the_paid_reply_and_call() {
    let lines: Vec<_> = TWO_CALLS.lines().collect();
    let ran = limit_after(&[lines[0], lines[1], lines[3]].join("\n"), None);
    assert_ne!(ran.report.1["setup"], true);
    assert_eq!(
        timeline(&ran.spans, "cm.tool_call", "cm.outcome"),
        [(6353, 7420, "succeeded")]
    );
    assert_eq!(
        timeline(&ran.spans, "cm.model_reply", "gen_ai.response.model"),
        [(5549, 6353, "claude-haiku-5-5")]
    );
    assert_first_reply_usage(&ran.spans);
}

#[test]
fn parallel_calls_and_a_subagent_keep_their_own_times() {
    let ran = work(SUBAGENT, ASKS, true);
    // The first reply came as three lines with one id.
    assert_eq!(
        timeline(&ran.spans, "cm.model_reply", "cm.agent_call"),
        [
            (11978, 13756, ""),
            (16768, 17887, ""),
            (18168, 19452, "toolu_3"),
            (19632, 20430, "toolu_3"),
            (20796, 23402, ""),
        ]
    );
    assert_eq!(
        timeline(&ran.spans, "cm.tool_call", "gen_ai.tool.call.id"),
        [
            (13562, 15763, "toolu_1"),
            (13756, 16768, "toolu_2"),
            (17887, 20796, "toolu_3"),
            (19452, 19632, "toolu_4"),
            (20430, 20787, "toolu_5"),
        ]
    );
}

#[test]
fn a_result_before_the_replys_last_line_does_not_split_the_reply() {
    let mut lines: Vec<_> = SUBAGENT.lines().collect();
    let result = lines.remove(7);
    assert!(result.contains("toolu_1") && result.contains("15.763"));
    let early = result.replace("15.763", "13.600");
    lines.insert(5, &early);
    let ran = work(&lines.join("\n"), ASKS, true);
    assert_eq!(
        timeline(&ran.spans, "cm.model_reply", "cm.agent_call")[..2],
        [(11978, 13756, ""), (16768, 17887, "")]
    );
}

#[test]
fn a_cut_off_stream_reports_like_a_worker_that_left_no_result() {
    // It ends inside the line with the second call's result.
    let end = TWO_CALLS.find("Exit code 1").unwrap();
    let stream = work(&TWO_CALLS[..end], "exit 1", true);
    let silent = work("", "exit 1", true);
    assert!(stream.report.0.ends_with("/release"));
    assert_eq!(stream.report, silent.report);
    assert_eq!(stream.spend, silent.spend);
    assert!(stream.spend["usage"].is_null());
    let worker = named(&stream.spans, "cm.worker");
    assert_eq!(
        attribute(worker, "cm.outcome")["stringValue"],
        "worker_failed"
    );
    let calls: Vec<_> = (stream.spans.iter())
        .filter(|span| span["name"] == "cm.tool_call")
        .collect();
    assert_eq!(calls.len(), 2);
    let open = calls
        .iter()
        .find(|span| attribute(span, "cm.outcome")["stringValue"] == "no_result")
        .unwrap();
    assert_eq!(at(open, "startTimeUnixNano"), 8263);
    let time = |span: &Value, key: &str| -> u64 { span[key].as_str().unwrap().parse().unwrap() };
    let ended = time(open, "endTimeUnixNano");
    assert!(time(worker, "startTimeUnixNano") <= ended);
    assert!(ended <= time(worker, "endTimeUnixNano"));
    assert_eq!(
        timeline(
            &stream
                .spans
                .iter()
                .filter(|span| span["name"] != "cm.tool_call")
                .cloned()
                .collect::<Vec<_>>(),
            "cm.model_reply",
            "cm.agent_call"
        ),
        [(5549, 6353, ""), (7420, 8263, "")]
    );
}

#[test]
fn unreadable_lines_cost_only_their_own_spans() {
    let mut lines: Vec<_> = TWO_CALLS.lines().collect();
    let odd = [
        "not json",
        "",
        "[]",
        r#"{"type":"assistant","message":"text"}"#,
        r#"{"type":"user","timestamp":"soon","message":{"content":[]}}"#,
        r#"{"type":"user","timestamp":"2026-12-14T21:36:07.420Z","message":{"content":"text"}}"#,
        r#"{"type":"user","timestamp":"2026-12-14T21:36:07.420Z","message":{"content":[{"type":"tool_result","tool_use_id":"unknown"}]}}"#,
        r#"{"type":"new_kind","message":7}"#,
    ];
    lines.splice(4..4, odd);
    let odd = work(&lines.join("\n"), ASKS, true);
    let plain = work(TWO_CALLS, ASKS, true);
    assert_eq!(odd.report, plain.report);
    assert_eq!(odd.spend, plain.spend);
    for name in ["cm.tool_call", "cm.model_reply"] {
        assert_eq!(
            timeline(&odd.spans, name, "cm.outcome"),
            timeline(&plain.spans, name, "cm.outcome")
        );
    }
    let warning = "is left out of the trace";
    assert_eq!(odd.stderr.matches(warning).count(), 1, "{}", odd.stderr);
    assert!(!plain.stderr.contains(warning), "{}", plain.stderr);
}

#[test]
fn a_stream_without_tracing_reports_the_same() {
    let on = work(TWO_CALLS, ASKS, true);
    let off = work(TWO_CALLS, ASKS, false);
    assert!(off.spans.is_empty());
    assert_eq!(on.report, off.report);
    assert_eq!(on.spend, off.spend);
    assert_eq!(on.stdout, off.stdout);
}

const SESSION: &str = "00000000-0000-4000-8000-000000000001";

/// The recordings are scrubbed of the session that Claude puts on every message.
fn in_session(output: &str) -> String {
    let start = format!(r#"{{"session_id":"{SESSION}","#);
    let lines = output.lines().map(|line| line.replacen('{', &start, 1));
    lines.collect::<Vec<_>>().join("\n")
}

fn assert_session(ran: &Ran, id: Option<&str>) {
    assert_eq!(ran.spend.get("session_id"), Some(&json!(id)));
    let span = attribute(named(&ran.spans, "cm.worker"), "cm.session_id");
    assert_eq!(span["stringValue"].as_str(), id);
}

#[test]
fn both_output_forms_name_the_session_on_the_spend_line_and_span() {
    let result = TWO_CALLS.lines().last().unwrap();
    for output in [TWO_CALLS, SUBAGENT, result] {
        let ran = work(&in_session(output), ASKS, true);
        assert_session(&ran, Some(SESSION));
        assert!(ran.spend["cost_usd"].is_number());
    }
}

#[test]
fn a_run_stopped_before_its_result_keeps_the_session_it_had_named() {
    let init = in_session(TWO_CALLS.lines().next().unwrap());
    let ran = work(&format!("{init}\n{{\"type\":\"assis"), "kill -9 $$", true);
    assert_session(&ran, Some(SESSION));
    assert!(ran.spend["usage"].is_null());
    // The `json` form prints nothing until its result.
    assert_session(&work("", "kill -9 $$", true), None);
}

#[test]
fn an_unusable_session_leaves_the_usage_and_cost() {
    let result = TWO_CALLS.lines().last().unwrap();
    for id in ["null", "7", "[]"] {
        let line = result.replacen('{', &format!(r#"{{"session_id":{id},"#), 1);
        let ran = work(&line, ASKS, true);
        assert_session(&ran, None);
        assert_eq!(ran.spend["cost_usd"], 0.0060512000000000005);
    }
}
