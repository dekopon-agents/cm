//! `cm capture`: a harness command run and recorded, or a finished Claude session imported.

#![allow(clippy::disallowed_methods)]

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use common::telemetry::{attribute, collector, named, spans};
use common::{Request, RunStore, StandIn, run_out, text, token, token_for, tool};
use serde_json::{Value, json};

struct Rig {
    dir: tempfile::TempDir,
    api: StandIn,
}

const COMPLETED: &str = r#"{"type":"turn.completed","usage":{"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0}}"#;

impl Rig {
    /// An API that stores runs, and an admin token for it.
    fn new() -> Self {
        let rig = Self::without_token();
        token(&rig.path("tokens"), "demo", "admin", None);
        rig
    }

    fn without_token() -> Self {
        let runs = RunStore::default();
        let api = StandIn::start(move |req, _| run_out(req).unwrap_or_else(|| runs.answer(req)));
        let dir = tempfile::tempdir().unwrap();
        for folder in ["here", "tokens/demo", "config/cm"] {
            std::fs::create_dir_all(dir.path().join(folder)).unwrap();
        }
        Self { dir, api }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn cm(&self, args: &[&str]) -> Command {
        let mut command = common::cm_command();
        let path = std::env::var("PATH").unwrap();
        command
            .current_dir(self.path("here"))
            .env("CM_API", &self.api.url)
            .env("CM_TOKEN_DIR", self.path("tokens"))
            .env("CM_EPOCH", "demo")
            .env("HOME", self.dir.path())
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("CODEX_HOME", self.path("codex"))
            .env("PATH", format!("{}:{path}", self.path("bin").display()))
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::null())
            .args(args);
        command
    }

    fn capture(&self, rest: &[&str]) -> Command {
        let mut command = self.cm(&["capture", "--stage", "second-opinion", "--card", "topic"]);
        command.args(rest);
        command
    }

    /// Runs `script` as `program exec` under `cm capture`.
    fn wrap(&self, program: &str, script: &str) -> Output {
        tool(&self.path("bin"), program, script);
        self.capture(&["--", program, "exec"]).output().unwrap()
    }

    fn posts(&self) -> Vec<Request> {
        let posts = self.api.requests().into_iter();
        posts.filter(|r| r.method == "POST").collect()
    }

    fn sent(&self) -> Vec<Value> {
        self.posts().iter().map(Request::json).collect()
    }

    fn lines(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.path("state/cm/spend.jsonl")).unwrap();
        (text.lines())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// What `cm spend push` stored and left.
    fn push(&self) -> Value {
        let out = self.cm(&["spend", "push", "--json"]).output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Codex's own journal of `thread`, with a turn of each id.
    fn journal(&self, thread: &str, turns: &[&str]) {
        let dir = self.path("codex/sessions/2026/03/05");
        std::fs::create_dir_all(&dir).unwrap();
        let mut lines = vec![json!({"type":"session_meta","payload":{"id":thread}})];
        lines.extend(turns.iter().map(|turn| {
            json!({"type":"turn_context","payload":{"turn_id":turn,"model":"actual","effort":"high"}})
        }));
        write_lines(&dir.join(format!("rollout-date-{thread}.jsonl")), &lines);
    }

    fn price(&self, model: &str) {
        std::fs::write(
            self.path("config/cm/settings.toml"),
            format!("[prices.{model}]\ninput = 2\ncached_input = 1\ncache_write = 3\noutput = 8\n"),
        )
        .unwrap();
    }

    /// A session of two models and a subagent, in Claude Code's shape.
    fn session(&self) -> PathBuf {
        let file = self.path(&format!("project/{SESSION}.jsonl"));
        write_lines(
            &file,
            &[
                json!({"type":"summary","summary":"PRIVATE"}),
                prompt("10:00:00", false, json!("PRIVATE question")),
                // One reply, a line per content block: its usage is the last line's.
                reply("10:00:05", false, "msg-1", "model-a", [3, 10, 100, 1]),
                reply("10:00:06", false, "msg-1", "model-a", [3, 10, 100, 40]),
                prompt(
                    "10:00:07",
                    false,
                    json!([{"type":"tool_result","tool_use_id":"t","content":"PRIVATE"}]),
                ),
                reply("10:00:09", false, "msg-2", "model-b", [5, 0, 0, 7]),
                prompt("10:01:00", false, json!([{"type":"text","text":"PRIVATE"}])),
                reply("10:01:30", false, "msg-3", "model-a", [1, 0, 110, 2]),
                reply("10:01:31", false, "msg-4", "<synthetic>", [0, 0, 0, 0]),
            ],
        );
        write_lines(
            &self.path(&format!("project/{SESSION}/subagents/agent-1.jsonl")),
            &[
                prompt("10:00:07", true, json!("PRIVATE task")),
                // Repeated from the session, as it stood when the subagent began.
                reply("10:00:05", true, "msg-1", "model-a", [3, 10, 100, 1]),
                reply("10:02:00", true, "msg-5", "model-a", [2, 0, 0, 8]),
            ],
        );
        file
    }

    fn import(&self, file: &Path) -> Output {
        let args = ["capture", "--stage", "operator", "--card", "operator"];
        let args = self.cm(&args).arg("--json").arg(file).output();
        args.unwrap()
    }
}

const SESSION: &str = "11111111-2222-4333-8444-555555555555";

fn write_lines(path: &Path, lines: &[Value]) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = std::fs::File::create(path).unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
}

fn prompt(at: &str, sidechain: bool, content: Value) -> Value {
    json!({"type":"user","sessionId":SESSION,"timestamp":format!("2026-03-05T{at}.250Z"),
        "isSidechain":sidechain,"uuid":"u","message":{"role":"user","content":content}})
}

/// `usage` is uncached input, cache writes, cache reads and output.
fn reply(at: &str, sidechain: bool, id: &str, model: &str, usage: [u64; 4]) -> Value {
    json!({"type":"assistant","sessionId":SESSION,"timestamp":format!("2026-03-05T{at}.750Z"),
        "isSidechain":sidechain,"uuid":"u","message":{"id":id,"role":"assistant","model":model,
        "content":[{"type":"text","text":"PRIVATE answer"}],
        "usage":{"input_tokens":usage[0],"cache_creation_input_tokens":usage[1],
            "cache_read_input_tokens":usage[2],"output_tokens":usage[3],"service_tier":"standard"}}})
}

fn unix(hour: u8, minute: u8, second: u8) -> u64 {
    let date = time::Date::from_calendar_date(2026, time::Month::March, 5).unwrap();
    let at = date.with_hms(hour, minute, second).unwrap().assume_utc();
    at.unix_timestamp().try_into().unwrap()
}

fn outcomes(out: &Output) -> Vec<String> {
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    (report["runs"].as_array().unwrap().iter())
        .map(|run| run["outcome"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_wrapped_command_keeps_its_input_output_and_exit() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "codex",
        &format!("printf '%s|' \"$@\"\ncat\necho '{COMPLETED}'\nprintf 'no newline'\nexit 3"),
    );
    let mut cm = rig
        .capture(&["--", "codex", "exec", "--json", "a b", "--", "-x"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    (cm.stdin.take().unwrap()).write_all(b"question\n").unwrap();
    let out = cm.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(3), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        format!("exec|--json|a b|--|-x|question\n{COMPLETED}\nno newline")
    );
    let sent = rig.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["stage"], "second-opinion");
    assert_eq!(sent[0]["card"], "topic");
    assert_eq!(sent[0]["input_tokens"], 1_000_000);
    assert_eq!(rig.lines()[0]["delivery"]["id"], sent[0]["id"]);
    // No packet, no result and no attempt.
    assert_eq!(std::fs::read_dir(rig.path("here")).unwrap().count(), 0);
    assert!(!rig.path("state/cm/attempts").exists());
}

#[test]
fn a_wrapped_command_ends_as_it_did_when_the_run_cannot_be_sent_or_kept() {
    let mut rig = Rig::new();
    rig.api = StandIn::start(|_, _| (503, common::problem("store", "offline")));
    let out = rig.wrap("codex", &format!("echo '{COMPLETED}'\nexit 3"));
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(text(&out).0, format!("{COMPLETED}\n"));
    let said = text(&out).1;
    assert!(
        said.contains("kept in the outbox") && said.contains("offline"),
        "{said}"
    );
    assert_eq!(rig.lines().len(), 1);
    // A signal's end is a shell's code for it.
    assert_eq!(rig.wrap("codex", "kill -9 $$").status.code(), Some(137));
    let rig = Rig::new();
    std::fs::create_dir_all(rig.path("state/cm/spend.jsonl")).unwrap();
    let out = rig.wrap("codex", &format!("echo '{COMPLETED}'\nexit 3"));
    assert_eq!(out.status.code(), Some(3));
    assert!(
        text(&out).1.contains("may not be recorded"),
        "{:?}",
        text(&out)
    );
}

#[test]
fn a_command_that_cannot_start_or_a_bad_settings_file_records_nothing() {
    let rig = Rig::new();
    let out = rig.capture(&["--", "no-such-harness"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).1.contains("no-such-harness"), "{:?}", text(&out));
    tool(&rig.path("bin"), "codex", "touch ran");
    let args = ["--settings", "absent.toml", "--", "codex"];
    let out = rig.capture(&args).output().unwrap();
    assert!(text(&out).1.contains("absent.toml"), "{:?}", text(&out));
    assert!(!rig.path("here/ran").exists());
    assert!(!rig.path("state").exists());
    assert!(rig.posts().is_empty());
}

#[test]
fn what_the_output_does_not_give_is_sent_empty_and_said() {
    let rig = Rig::new();
    let out = rig.wrap("codex", "echo plain words");
    assert_eq!(out.status.code(), Some(0));
    let said = text(&out).1;
    assert!(said.contains("without its counts, model, effort"), "{said}");
    assert!(said.contains("--json for codex exec"), "{said}");
    // Claude's output names no effort, and two models when it ran a second one beside.
    let result = |models: Value| {
        json!({"type":"result","session_id":"s-1","total_cost_usd":0.25,"modelUsage":models,
            "usage":{"input_tokens":3,"cache_creation_input_tokens":10,
                "cache_read_input_tokens":8,"output_tokens":4}})
    };
    let one = result(json!({"model-a":{"inputTokens":3}}));
    let said = text(&rig.wrap("claude", &format!("echo '{one}'"))).1;
    assert!(said.contains("without its effort,"), "{said}");
    assert!(!said.contains("price") && !said.contains("cost"), "{said}");
    let two = result(json!({"model-a":{"inputTokens":3},"model-b":{"inputTokens":1}}));
    let said = text(&rig.wrap("claude", &format!("echo '{two}'"))).1;
    assert!(said.contains("without its model, effort,"), "{said}");
    let sent = rig.sent();
    let [plain, one, two] = &sent[..] else {
        panic!("{sent:?}");
    };
    assert_eq!(plain["harness"], "codex-exec");
    assert_eq!(
        (&plain["model"], &plain["effort"]),
        (&json!(""), &json!(""))
    );
    assert!(plain["input_tokens"].is_null() && plain["cost_usd"].is_null());
    assert_eq!(one["harness"], "claude-print");
    assert_eq!(
        (&one["model"], &one["effort"]),
        (&json!("model-a"), &json!(""))
    );
    assert_eq!(one["input_tokens"], 21);
    assert_eq!(
        (&one["cost_usd"], &one["session"]),
        (&json!(0.25), &json!("s-1"))
    );
    assert_eq!(two["model"], "");
    assert_eq!(two["cost_usd"], 0.25);
}

#[test]
fn a_counted_codex_run_warns_when_its_model_has_no_price() {
    let rig = Rig::new();
    let run = |thread: &str| {
        let started = json!({"type":"thread.started","thread_id":thread});
        let out = rig.wrap(
            "codex",
            &format!("echo '{started}'\necho '{COMPLETED}'\nexit 3"),
        );
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(text(&out).0, format!("{started}\n{COMPLETED}\n"));
        text(&out).1
    };
    rig.price("other");
    rig.journal("fresh", &["one"]);
    let warning = run("fresh");
    rig.journal("resumed", &["one", "two"]);
    let said = run("resumed");
    assert!(
        said.contains("counts") && said.contains("other turns"),
        "{said}"
    );
    assert!(!said.contains("price"), "{said}");
    rig.price("actual");
    rig.journal("priced", &["one"]);
    assert_eq!(run("priced"), "");
    let sent = rig.sent();
    assert_eq!(sent[0]["input_tokens"], 1_000_000);
    assert_eq!(sent[0]["cached_input_tokens"], 0);
    assert_eq!(sent[0]["cache_write_input_tokens"], 0);
    assert_eq!(sent[0]["output_tokens"], 0);
    assert!(sent[0]["cost_usd"].is_null());
    assert_eq!(
        (&sent[0]["model"], &sent[0]["effort"]),
        (&json!("actual"), &json!("high"))
    );
    assert!(sent[1]["input_tokens"].is_null() && sent[1]["output_tokens"].is_null());
    assert_eq!(sent[1]["session"], "resumed");
    assert_eq!(sent[2]["cost_usd"], 2.0);
    let id = sent[0]["id"].as_str().unwrap();
    assert_eq!(
        warning,
        format!("cm capture: run {id}: cost unknown because model actual has no [prices] row\n")
    );
}

#[test]
fn a_wrapped_command_keeps_the_shape_of_its_own_run() {
    let rig = Rig::new();
    std::fs::write(rig.path("here/a.rs"), "a\n").unwrap();
    rig.journal("thread-1", &["one"]);
    let read = json!({"type":"item.completed","item":{"id":"item_1","type":"command_execution",
        "command":"/bin/zsh -lc 'cat a.rs'","aggregated_output":"a\n"}});
    rig.wrap(
        "codex",
        &format!(
            "echo '{{\"type\":\"thread.started\",\"thread_id\":\"thread-1\"}}'\ncat <<'END'\n{read}\nEND"
        ),
    );
    // A resumed session's file holds the run before, whose replies are not this one's.
    let line = |at: &str, id: &str| {
        json!({"type":"assistant","timestamp":at,"message":{"id":id,"model":"model-a",
            "content":[{"type":"tool_use","id":format!("call-{id}"),"name":"Read",
                "input":{"file_path":"a.rs"}}]}})
    };
    let (before, own) = (
        line("2026-03-05T10:00:00.250Z", "msg-1"),
        line("2999-03-05T10:00:00.250Z", "msg-2"),
    );
    let deeper = line("2999-03-05T10:00:01.250Z", "msg-3");
    let script = format!(
        r#"folder=$HOME/.claude/projects/$(pwd -P | LC_ALL=C sed 's/[^a-zA-Z0-9]/-/g')
mkdir -p "$folder/session-1/subagents/group"
printf '%s\n' '{before}' '{own}' > "$folder/session-1.jsonl"
echo '{deeper}' > "$folder/session-1/subagents/group/agent-1.jsonl"
echo '{{"type":"result","session_id":"session-1","permission_denials":[]}}'"#
    );
    rig.wrap("claude", &script);
    let shapes: Vec<_> = (rig.sent().iter_mut())
        .map(|run| {
            let mut shape = run["shape"].take();
            assert!(shape["wall_ms"].take().is_u64(), "{run}");
            shape
        })
        .collect();
    let read = "a read has no recorded output";
    assert_eq!(
        shapes,
        [
            json!({"wall_ms":null,"tool_calls":{"command_execution":1},"read_commands":1,
                "read_commands_output_bytes":2,"files_read":1,"read_paths":["a.rs"],"refused":0,
                "left_out":{"model_calls":"the Codex journal holds no token totals"}}),
            json!({"wall_ms":null,"model_calls":2,"tool_calls":{"Read":2},"read_commands":0,
                "read_commands_output_bytes":0,"read_calls":2,"files_read":1,
                "read_paths":["a.rs"],"refused":0,"left_out":{"read_calls_output_bytes":read}}),
        ]
    );
}

#[test]
fn a_run_without_a_good_admin_token_waits_and_the_next_capture_sends_it() {
    let rig = Rig::without_token();
    // Tokens a worker's run would go with. A captured run never does.
    token(&rig.path("tokens"), "demo", "work", Some("second-opinion"));
    token(&rig.path("tokens"), "demo", "run", None);
    token(&rig.path("tokens"), "demo", "read", None);
    let script = format!("echo '{COMPLETED}'");
    let said = text(&rig.wrap("codex", &script)).1;
    assert!(
        said.contains("waits in the outbox for an admin token of epoch demo"),
        "{said}"
    );
    assert!(rig.posts().is_empty());
    token_for(&rig.path("tokens"), "demo", "admin", None, "-1h");
    let said = text(&rig.wrap("codex", &script)).1;
    assert!(
        said.contains("waits in the outbox for an admin token of epoch demo"),
        "{said}"
    );
    assert!(said.contains("token_expired"), "{said}");
    // The API turned these down.
    let refused = rig.posts().len();
    token(&rig.path("tokens"), "demo", "admin", None);
    let said = text(&rig.wrap("codex", &script)).1;
    assert!(!said.contains("admin"), "{said}");
    let sent = rig.sent().split_off(refused);
    let ids: Vec<_> = sent.iter().map(|run| &run["id"]).collect();
    let lines = rig.lines();
    let kept: Vec<_> = lines.iter().map(|line| &line["delivery"]["id"]).collect();
    // Its own first, then the two that waited.
    assert_eq!(ids, [kept[2], kept[0], kept[1]]);
    assert_eq!(rig.push(), json!({"stored":0,"unsent":0}));
    let out = rig.cm(&["spend", "--json"]).output().unwrap();
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["sources"], json!({"api":3,"outbox":0}));
}

#[test]
fn a_stopped_capture_ends_its_command_and_records_the_run() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "codex",
        "echo '{\"type\":\"thread.started\",\"thread_id\":\"thread-1\"}'\ntouch started\nsleep 60",
    );
    let cm = rig
        .capture(&["--", "codex", "exec"])
        .env("CM_TEST_GRACE_MS", "200")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while !rig.path("here/started").exists() {
        assert!(started.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let kill = Command::new("kill").arg(cm.id().to_string()).status();
    assert!(kill.unwrap().success());
    let out = cm.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(143), "{:?}", text(&out));
    assert!(started.elapsed().as_secs() < 30);
    assert_eq!(rig.sent()[0]["session"], "thread-1");
}

/// More than one, since which came first after the command ended was once a coin toss.
#[test]
fn a_second_signal_while_the_command_is_stopped_does_not_lose_the_run() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "codex",
        &format!("trap '' INT TERM\necho '{COMPLETED}'\ntouch \"$1\"\nsleep 60"),
    );
    let runs: Vec<_> = (0..8)
        .map(|n| {
            let started = format!("started-{n}");
            let mut command = rig.capture(&["--", "codex", &started]);
            command.env("CM_TEST_GRACE_MS", "1500");
            command.stdout(Stdio::null()).stderr(Stdio::piped());
            (command.spawn().unwrap(), rig.path("here").join(started))
        })
        .collect();
    let since = std::time::Instant::now();
    while !runs.iter().all(|(_, started)| started.exists()) {
        assert!(since.elapsed().as_secs() < 30);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    for _ in 0..2 {
        for (cm, _) in &runs {
            let id = cm.id().to_string();
            let kill = Command::new("kill").args(["-INT", &id]).status();
            assert!(kill.unwrap().success());
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    for (cm, _) in runs {
        let out = cm.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(130), "{:?}", text(&out));
    }
    let lines = rig.lines();
    assert_eq!(lines.len(), 8);
    for line in lines {
        assert_eq!(line["delivery"]["input_tokens"], 1_000_000);
    }
    assert_eq!(rig.push()["unsent"], 0);
}

/// As `2>&1 | head -n 1` leaves it.
#[test]
fn a_closed_standard_error_changes_neither_the_record_nor_the_exit() {
    let result = |effort: &str| {
        format!(
            r#"echo '{{"type":"result","session_id":"s-1","modelUsage":{{"model-a":{{}}}},{effort}"usage":{{"input_tokens":3,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":4}}}}'"#
        )
    };
    let closed = |mut command: Command| {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        command.stdout(writer.try_clone().unwrap()).stderr(writer);
        command.status().unwrap().code()
    };
    // With no token there is a word before the run is kept, for its effort, and one after.
    let rig = Rig::without_token();
    tool(
        &rig.path("bin"),
        "claude",
        &format!("{}\nexit 3", result("")),
    );
    assert_eq!(closed(rig.capture(&["--", "claude", "-p"])), Some(3));
    assert_eq!(rig.lines().len(), 1);
    // A run that lacks nothing has only the later word.
    rig.price("actual");
    tool(
        &rig.path("bin"),
        "codex",
        &format!(
            "echo '{{\"type\":\"thread.started\",\"thread_id\":\"fresh\"}}'\necho '{COMPLETED}'\nexit 3"
        ),
    );
    rig.journal("fresh", &["one"]);
    assert_eq!(closed(rig.capture(&["--", "codex", "exec"])), Some(3));
    assert_eq!(rig.lines().len(), 2);
    // A cut line is told before a session is kept.
    let file = rig.session();
    let mut cut = std::fs::read(&file).unwrap();
    cut.extend(b"{");
    std::fs::write(&file, cut).unwrap();
    closed(rig.capture(&[file.to_str().unwrap()]));
    assert_eq!(rig.lines().len(), 4);
}

#[test]
fn a_wrapped_cm_cannot_forward_a_disabled_trace() {
    let rig = Rig::new();
    let out = rig
        .capture(&["--", env!("CARGO_BIN_EXE_cm"), "health"])
        .env("TRACEPARENT", common::telemetry::TRACEPARENT)
        .env("OTEL_TRACES_EXPORTER", "none")
        .output()
        .unwrap();
    let sent = rig.api.requests();
    assert!(sent.iter().any(|r| r.path == "/health"), "{:?}", text(&out));
    sent.iter().for_each(common::telemetry::untraced);
}

#[test]
fn a_wrapped_command_has_a_span_of_its_own() {
    let rig = Rig::new();
    let otlp = collector();
    tool(&rig.path("bin"), "codex", &format!("echo '{COMPLETED}'"));
    let out = rig
        .capture(&["--", "codex", "exec"])
        .env(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            format!("{}/v1/traces", otlp.url),
        )
        .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let spans = spans(&otlp, "/v1/traces", "PRIVATE");
    let span = named(&spans, "cm.capture");
    let posts = rig.posts();
    assert_eq!(
        attribute(span, "cm.launch_id")["stringValue"],
        posts[0].json()["id"]
    );
    assert_eq!(attribute(span, "cm.lane")["stringValue"], "second-opinion");
    assert_eq!(attribute(span, "cm.outcome")["stringValue"], "succeeded");
    assert!(!attribute(span, "gen_ai.usage.input_tokens").is_null());
    common::telemetry::sent_in(&posts[0], &spans, span);
}

#[test]
fn a_session_is_one_run_a_model_with_each_reply_counted_once() {
    let rig = Rig::new();
    let file = rig.session();
    std::fs::write(
        rig.path("config/cm/settings.toml"),
        "[prices.model-a]\ninput = 1000\ncached_input = 100\ncache_write = 2000\noutput = 10000\n",
    )
    .unwrap();
    let out = rig.import(&file);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(text(&out).1, "");
    assert_eq!(outcomes(&out), ["stored", "stored"]);
    let sent = rig.sent();
    let [a, b] = &sent[..] else {
        panic!("{sent:?}");
    };
    // msg-1, msg-3 and the subagent's msg-5: 6 fresh, 10 written, 210 read, 50 out.
    assert_eq!(a["model"], "model-a");
    assert_eq!(a["input_tokens"], 226);
    assert_eq!(a["cached_input_tokens"], 210);
    assert_eq!(a["cache_write_input_tokens"], 10);
    assert_eq!(a["output_tokens"], 50);
    let cost = a["cost_usd"].as_f64().unwrap();
    assert!((cost - 0.547).abs() < 1e-9, "{cost}");
    assert_eq!(a["ended"], unix(10, 2, 0));
    assert_eq!(
        a["record"],
        json!({"partial":true,"replies":3,"turns":2,"first":unix(10, 0, 0),"last":unix(10, 2, 0),
            "usage":{"input_tokens":6,"cache_creation_input_tokens":10,
                "cache_read_input_tokens":210,"output_tokens":50}})
    );
    assert_eq!(b["model"], "model-b");
    assert_eq!(
        (&b["input_tokens"], &b["output_tokens"]),
        (&json!(5), &json!(7))
    );
    assert!(b["cost_usd"].is_null());
    assert_eq!(b["ended"], unix(10, 0, 9));
    assert_eq!(b["record"]["replies"], 1);
    assert_ne!(a["id"], b["id"]);
    for run in [a, b] {
        assert_eq!(run["session"], SESSION);
        assert_eq!(
            (&run["stage"], &run["card"]),
            (&json!("operator"), &json!("operator"))
        );
        assert_eq!(run["harness"], "claude");
        assert!(run["launch"].is_null() && run["shape"].is_null());
    }
    let kept = std::fs::read_to_string(rig.path("state/cm/spend.jsonl")).unwrap();
    assert!(!kept.contains("PRIVATE"), "{kept}");
}

/// The files Claude Code 2.1.357 wrote for a session with a subagent on another model, its
/// replies from a stand-in and its text scrubbed. The first reply is two lines of one id.
#[test]
fn a_recorded_session_counts_its_repeated_reply_once_and_its_subagent() {
    let rig = Rig::new();
    let session = "5e551011-0000-4000-8000-000000000001";
    let recorded = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/capture");
    let out = rig.import(&recorded.join(format!("{session}.jsonl")));
    assert_eq!(text(&out).1, "");
    assert_eq!(outcomes(&out), ["stored", "stored"]);
    let counted: Vec<_> = (rig.sent().iter())
        .map(|run| {
            assert_eq!(run["session"], session);
            assert_eq!(run["record"]["turns"], 1);
            assert!(run["shape"].is_null());
            assert!(!run.to_string().contains("scrubbed"));
            json!([
                run["model"],
                run["record"]["replies"],
                run["input_tokens"],
                run["output_tokens"]
            ])
        })
        .collect();
    assert_eq!(
        counted,
        [
            json!(["claude-haiku-5-5", 1, 33, 100]),
            json!(["claude-opus-5-6", 2, 66, 200])
        ]
    );
    let subagent = recorded.join(session).join("subagents/agent-1.jsonl");
    let said = text(&rig.import(&subagent)).1;
    assert!(said.contains("subagent's file"), "{said}");
}

#[test]
fn a_second_import_stores_nothing_new_and_leaves_nothing_unsent() {
    let rig = Rig::new();
    let file = rig.session();
    assert_eq!(outcomes(&rig.import(&file)), ["stored", "stored"]);
    assert_eq!(outcomes(&rig.import(&file)), ["stored", "stored"]);
    assert_eq!(rig.lines().len(), 2);
    // Another machine's outbox knows nothing of the first, so the API answers.
    std::fs::rename(rig.path("state"), rig.path("first-state")).unwrap();
    let ids = |rig: &Rig| {
        rig.sent()
            .iter()
            .map(|r| r["id"].clone())
            .collect::<Vec<_>>()
    };
    let before = ids(&rig).len();
    assert_eq!(outcomes(&rig.import(&file)), ["stored", "stored"]);
    assert_eq!(ids(&rig)[..before], ids(&rig)[before..]);
    // model-a went on after the import. That import stands, here and there.
    let more = reply("10:09:00", false, "msg-9", "model-a", [1, 1, 1, 1]);
    let mut text_now = std::fs::read_to_string(&file).unwrap();
    text_now.push_str(&format!("{more}\n"));
    std::fs::write(&file, text_now).unwrap();
    for state in ["the same outbox", "a third"] {
        let out = rig.import(&file);
        assert!(out.status.success(), "{state}: {:?}", text(&out));
        // model-b's record has the session's last time, which has changed too.
        assert_eq!(
            outcomes(&out),
            ["imported_before", "imported_before"],
            "{state}"
        );
        assert_eq!(rig.push(), json!({"stored":0,"unsent":0}), "{state}");
        std::fs::remove_dir_all(rig.path("state")).unwrap();
    }
    let out = (rig.capture(&[]).arg(&file).output()).unwrap();
    assert!(text(&out).0.contains("imported before"), "{:?}", text(&out));
}

#[test]
fn a_session_imported_twice_without_a_token_waits_once() {
    let rig = Rig::without_token();
    let file = rig.session();
    for _ in 0..2 {
        let out = rig.import(&file);
        assert!(out.status.success());
        assert_eq!(outcomes(&out), ["waits_for_admin", "waits_for_admin"]);
        assert!(
            text(&out)
                .1
                .contains("--template run:record:all --slot admin"),
            "{:?}",
            text(&out)
        );
    }
    assert_eq!(rig.lines().len(), 2);
    token(&rig.path("tokens"), "demo", "admin", None);
    // The API got the runs, and cm lost its answers: a later import settles them.
    assert_eq!(outcomes(&rig.import(&file)), ["stored", "stored"]);
    std::fs::remove_file(rig.path("state/cm/spend.delivery")).unwrap();
    assert_eq!(rig.push(), json!({"stored":2,"unsent":0}));
    assert_eq!(rig.lines().len(), 2);
}

/// Two outboxes hold the session under different stages, and the other's was stored first.
#[test]
fn a_waiting_import_that_meets_an_earlier_one_says_so_whichever_command_sends_it() {
    for push in [true, false] {
        let rig = Rig::without_token();
        let file = rig.session();
        let waits = ["waits_for_admin", "waits_for_admin"];
        assert_eq!(outcomes(&rig.import(&file)), waits);
        token(&rig.path("tokens"), "demo", "admin", None);
        let mut other = rig.capture(&["--json"]);
        other.arg(&file).env("XDG_STATE_HOME", rig.path("other"));
        assert_eq!(outcomes(&other.output().unwrap()), ["stored", "stored"]);
        let said = if push {
            let out = rig.cm(&["spend", "push", "--json"]).output().unwrap();
            let report: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(report, json!({"stored":0,"unsent":0,"imported_before":2}));
            text(&out).1
        } else {
            text(&rig.wrap("codex", &format!("echo '{COMPLETED}'"))).1
        };
        for model in ["model-a", "model-b"] {
            let told = format!("session {SESSION}'s use of {model}, was imported before");
            assert!(said.contains(&told), "{push}: {said}");
        }
        // Told once, and a later import of the same file still knows it.
        assert_eq!(rig.push(), json!({"stored":0,"unsent":0}));
        let before = ["imported_before", "imported_before"];
        assert_eq!(outcomes(&rig.import(&file)), before);
    }
}

#[test]
fn a_direct_conflict_is_still_one_at_the_next_import() {
    let rig = Rig::new();
    let file = rig.session();
    let mut other = rig.capture(&["--json"]);
    other.arg(&file).env("XDG_STATE_HOME", rig.path("other"));
    assert_eq!(outcomes(&other.output().unwrap()), ["stored", "stored"]);
    for _ in 0..2 {
        let before = ["imported_before", "imported_before"];
        assert_eq!(outcomes(&rig.import(&file)), before);
    }
    let out = rig.cm(&["spend", "push"]).output().unwrap();
    assert_eq!(text(&out).0, "0 stored, 0 unsent\n");
}

#[test]
fn a_session_that_waits_asks_for_the_token_of_the_epoch_it_waits_under() {
    let rig = Rig::without_token();
    let file = rig.session();
    rig.import(&file);
    let mut later = rig.capture(&[file.to_str().unwrap()]);
    let said = text(&later.env("CM_EPOCH", "next").output().unwrap()).1;
    assert!(
        said.contains("--epoch demo") && !said.contains("next "),
        "{said}"
    );
}

#[test]
fn a_subagents_own_file_is_refused_naming_its_sessions() {
    let rig = Rig::new();
    let file = rig.session();
    let subagent = rig.path(&format!("project/{SESSION}/subagents/agent-1.jsonl"));
    let copy = rig.path("copy.jsonl");
    std::fs::copy(&subagent, &copy).unwrap();
    let whole = file.canonicalize().unwrap();
    for (given, named) in [
        (&subagent, whole.to_str().unwrap()),
        (&copy, &format!("{SESSION}.jsonl")),
    ] {
        let out = rig.import(given);
        assert_eq!(out.status.code(), Some(1));
        let said = text(&out).1;
        assert!(
            said.contains("subagent's file") && said.contains(named),
            "{said}"
        );
    }
    assert!(!rig.path("state").exists());
    assert!(rig.posts().is_empty());
}

#[test]
fn a_file_with_no_replies_is_refused_and_a_cut_line_is_said() {
    let rig = Rig::new();
    let file = rig.path("empty.jsonl");
    write_lines(
        &file,
        &[
            prompt("10:00:00", false, json!("hello")),
            reply("10:00:01", false, "msg-1", "<synthetic>", [0, 0, 0, 0]),
        ],
    );
    let out = rig.import(&file);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out).1.contains("no model's reply"),
        "{:?}",
        text(&out)
    );
    let file = rig.session();
    let mut cut = std::fs::read(&file).unwrap();
    cut.extend(b"{\"type\":\"assistant\",\"sess");
    std::fs::write(&file, cut).unwrap();
    let out = rig.import(&file);
    assert_eq!(outcomes(&out), ["stored", "stored"]);
    assert!(
        text(&out)
            .1
            .contains("could not be read, and are left out: 1"),
        "{:?}",
        text(&out)
    );
}
