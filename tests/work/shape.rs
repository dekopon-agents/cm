//! What a run's `shape` holds in the API and on the spend line, and what it leaves out.

use super::*;

const TREE: &[(&str, &str)] = &[
    (".gitignore", "/target/\n"),
    ("src.txt", "a\n"),
    ("src/a.rs", "a\n"),
    ("src/b.rs", "b\n"),
    ("src/c.rs", "c\n"),
    ("src/d.rs", "d\n"),
];

/// The run the API was sent, without its wall time, which is checked on the way.
fn shape(api: &StandIn) -> Value {
    let requests = api.requests();
    let sent = requests.iter().find(|r| r.path.ends_with("/runs")).unwrap();
    let mut shape = sent.json()["shape"].take();
    let wall = shape.as_object_mut().unwrap().remove("wall_ms").unwrap();
    assert!((50..60_000).contains(&wall.as_u64().unwrap()), "{wall}");
    shape
}

fn item(event: &str, command: &str, output: &str, id: &str) -> String {
    let item = json!({"id": id, "type": "command_execution", "command": command,
        "aggregated_output": output});
    json!({"type": event, "item": item}).to_string()
}

fn ran(command: &str, output: &str, id: &str) -> String {
    format!(
        "{}\n{}",
        item("item.started", command, "", id),
        item("item.completed", command, output, id)
    )
}

fn total(input: u64) -> String {
    json!({"type": "event_msg", "payload": {"type": "token_count",
        "info": {"total_token_usage": {"input_tokens": input}}}})
    .to_string()
}

fn turn(id: &str) -> String {
    json!({"type": "turn_context", "payload": {"turn_id": id}}).to_string()
}

/// A review by Codex whose thread left `journal`, if any, and the shape it was stored with.
fn codex(events: &[String], journal: Option<&[String]>) -> Value {
    codex_after(|_| (), events, journal)
}

/// As `codex`, once `before` has seen cm's state folder.
fn codex_after(before: impl Fn(&Path), events: &[String], journal: Option<&[String]>) -> Value {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "review", TREE);
    let api = api(reply("review", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (200, receipt("judged")))
    });
    let state = tokens.join("state/cm");
    std::fs::create_dir_all(&state).unwrap();
    before(&state);
    let home = dir.path().join("codex");
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    if let Some(lines) = journal {
        let meta = json!({"type": "session_meta", "payload": {"id": "thread-1"}});
        std::fs::write(
            home.join("sessions/thread-1.jsonl"),
            format!("{meta}\n{}\n", lines.join("\n")),
        )
        .unwrap();
    }
    let printed = dir.path().join("printed");
    let started = json!({"type": "thread.started", "thread_id": "thread-1"});
    std::fs::write(&printed, format!("{started}\n{}\n", events.join("\n"))).unwrap();
    let script = r#"cat > /dev/null; cat "$PRINTED"; sleep 0.1
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json"#;
    let env = [
        ("CODEX_HOME", home.to_str().unwrap()),
        ("PRINTED", printed.to_str().unwrap()),
    ];
    let out = run(
        (&api.url, &tokens),
        &work,
        "review",
        &[],
        script,
        &env,
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    shape(&api)
}

#[test]
fn a_codex_review_keeps_its_calls_and_the_files_its_commands_read() {
    let events = [
        ran(
            r#"/bin/zsh -lc "cd src && sed -n 1,40p a.rs b.rs; cat c.rs; git status; nl -ba d.rs | head""#,
            "twelve bytes",
            "item_1",
        ),
        json!({"type": "item.completed",
            "item": {"id": "item_2", "type": "agent_message", "text": "Done"}})
        .to_string(),
    ];
    let journal = [turn("turn-1"), total(5), total(9), total(9), total(20)];
    assert_eq!(
        codex(&events, Some(&journal)),
        json!({
            "packet_bytes": 13, "added_bytes": 0,
            "model_calls": 3, "tool_calls": {"command_execution": 1},
            "read_commands": 1, "read_commands_output_bytes": 12, "files_read": 4,
            "read_paths": ["src/a.rs", "src/b.rs", "src/c.rs", "src/d.rs"], "refused": 0,
        })
    );
}

#[test]
fn the_shape_needs_no_attempt_record() {
    let blocked = |state: &Path| std::fs::write(state.join("attempts"), "occupied").unwrap();
    let events = [ran("/bin/zsh -lc 'cat src/a.rs'", "a\n", "item_1")];
    let shape = codex_after(blocked, &events, Some(&[turn("turn-1"), total(5)]));
    assert_eq!(shape["model_calls"], 1, "{shape}");
    assert_eq!(shape["files_read"], 1, "{shape}");
}

#[test]
fn a_search_reads_the_file_it_names_and_not_a_folder() {
    let events = [
        ran("/bin/zsh -lc 'rg word src'", "found", "item_1"),
        ran(r#"/bin/zsh -lc "rg 'a|b' src/a.rs""#, "a\n", "item_2"),
    ];
    let shape = codex(&events, None);
    assert_eq!(shape["tool_calls"], json!({"command_execution": 2}));
    assert_eq!(shape["read_commands"], 1);
    assert_eq!(shape["read_commands_output_bytes"], 2);
    assert_eq!(shape["read_paths"], json!(["src/a.rs"]));
}

/// Codex redacts a printed command after quoting it, which can leave the rest outside the quotes.
#[test]
fn a_command_that_is_no_whole_wrapper_does_not_hold_up_the_report() {
    let events = [
        ran("cat src/a.rs | head; ls", "a\n", "item_1"),
        ran("<command included NUL byte>", "", "item_2"),
        ran(
            r#"/bin/zsh -lc "rg -n \"token: [REDACTED_SECRET]" src && sed -n '1,40p' src/b.rs""#,
            "b\n",
            "item_3",
        ),
    ];
    let shape = codex(&events, None);
    assert_eq!(shape["tool_calls"], json!({"command_execution": 3}));
    assert_eq!(shape["read_commands"], 1, "{shape}");
    assert_eq!(shape["read_paths"], json!(["src/a.rs"]));
}

#[test]
fn a_codex_read_that_never_ended_leaves_out_the_output_and_no_more() {
    let whole = ran("/bin/zsh -lc 'cat src/a.rs'", "a\n", "item_1");
    let cut = |command: &str| item("item.started", command, "", "item_2");
    let shape = codex(&[whole.clone(), cut("/bin/zsh -lc 'cat src/b.rs'")], None);
    assert_eq!(shape["tool_calls"], json!({"command_execution": 2}));
    assert_eq!(shape["read_commands"], 2);
    assert_eq!(shape["read_paths"], json!(["src/a.rs", "src/b.rs"]));
    assert_eq!(shape.get("read_commands_output_bytes"), None, "{shape}");
    assert_eq!(
        shape["left_out"]["read_commands_output_bytes"],
        "a read has no recorded output"
    );
    // A command that reads nothing takes nothing from the total, and an empty output is a size.
    let empty = ran("/bin/zsh -lc 'cat src/b.rs'", "", "item_3");
    let shape = codex(&[empty, cut("/bin/zsh -lc 'cargo test'")], None);
    assert_eq!(shape["read_commands_output_bytes"], 0, "{shape}");
    assert_eq!(shape["left_out"].as_object().unwrap().len(), 1, "{shape}");
}

#[test]
fn codex_model_calls_are_left_out_when_the_journal_cannot_give_them() {
    let events = [ran("/bin/zsh -lc 'cat src/a.rs'", "a\n", "item_1")];
    let earlier = [turn("turn-1"), total(5), turn("turn-2"), total(9)];
    let untold = [turn("turn-1")];
    let broken = [turn("turn-1"), "{".to_owned()];
    for (journal, why) in [
        (None, "no one journal"),
        (Some(&earlier[..]), "holds another turn"),
        (Some(&untold[..]), "no token totals"),
        (Some(&broken[..]), "could not be read: EOF"),
    ] {
        let shape = codex(&events, journal);
        assert_eq!(shape.get("model_calls"), None, "{shape}");
        let left_out = shape["left_out"].as_object().unwrap();
        assert_eq!(left_out.len(), 1, "{shape}");
        let said = left_out["model_calls"].as_str().unwrap();
        assert!(said.contains(why), "{said}");
        assert_eq!(shape["tool_calls"]["command_execution"], 1);
        assert_eq!(shape["read_commands"], 1);
    }
}

/// Runs Claude under a profile, traced. `transcript` writes its session, in `$folder`.
fn claude(transcript: &str) -> (Value, Value) {
    use common::telemetry::{collector, named, spans};
    let op = operator::Operator::new(false, TREE);
    let profile = op.claude();
    op.gauge("claude:testing", Some(&profile), &operator::weekly(0, None));
    let result = json!({"type": "result", "session_id": "session-1", "total_cost_usd": 0.5,
        "permission_denials": [{"tool_name": "Bash", "tool_use_id": "call-9",
            "tool_input": {"command": "git push"}}],
        "usage": {"input_tokens": 1, "cache_creation_input_tokens": 5,
            "cache_read_input_tokens": 3, "output_tokens": 4}});
    tool(
        &op.path("bin"),
        "harness",
        &format!(
            r#"set -eu
cat > /dev/null
here=$(pwd -P)
folder=$CLAUDE_CONFIG_DIR/projects/$(printf %s "$here" | LC_ALL=C sed 's/[^a-zA-Z0-9]/-/g')
{transcript}
sleep 0.1
echo '{result}'
echo '{{"ask":"decision"}}' > .cm/result.json"#
        ),
    );
    let api = operator::work_api(op.claim());
    let otlp = collector();
    let out = op
        .work(&api)
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    // The paths a run read stay off its span.
    let spans = spans(&otlp, "/v1/traces", "a.rs");
    (shape(&api), named(&spans, "cm.worker").clone())
}

#[test]
fn a_claude_run_counts_each_reply_and_call_once_with_its_subagents() {
    let said = |id: &str, cwd: &str, block: Value| {
        json!({"type": "assistant", "cwd": cwd,
            "message": {"id": id, "model": "model-a", "content": [block]}})
        .to_string()
    };
    let call = |id: &str, name: &str, input: Value| json!({"type": "tool_use", "id": id, "name": name, "input": input});
    let gave = |id: &str, content: Value| {
        json!({"type": "user", "message": {"content":
            [{"type": "tool_result", "tool_use_id": id, "content": content}]}})
        .to_string()
    };
    let read = said(
        "reply-1",
        "HERE",
        call("call-1", "Read", json!({"file_path": "HERE/src/b.rs"})),
    );
    let main = [
        json!({"type": "user", "message": {"content": "Do the work."}}).to_string(),
        said(
            "reply-1",
            "HERE",
            json!({"type": "text", "text": "Reading"}),
        ),
        read.clone(),
        read.clone(),
        gave("call-1", json!([{"type": "text", "text": "seven b"}])),
        said(
            "reply-1",
            "HERE",
            call("call-2", "Grep", json!({"path": "src/d.rs"})),
        ),
        said(
            "reply-2",
            "HERE/src",
            call("call-3", "Bash", json!({"command": "cat a.rs"})),
        ),
        gave("call-3", json!("four")),
        json!({"type": "assistant", "cwd": "HERE", "message":
            {"id": "local-1", "model": "<synthetic>", "content": []}})
        .to_string(),
    ];
    // A subagent's file repeats a line of the session's.
    let agent = [
        read,
        said(
            "reply-3",
            "HERE",
            call("call-4", "Read", json!({"file_path": "HERE/src/c.rs"})),
        ),
        gave("call-4", json!("c")),
    ];
    let (shape, span) = claude(&format!(
        r#"mkdir -p "$folder/session-1/subagents"
sed "s|HERE|$here|g" > "$folder/session-1.jsonl" <<'END'
{}
END
sed "s|HERE|$here|g" > "$folder/session-1/subagents/agent-1.jsonl" <<'END'
{}
END"#,
        main.join("\n"),
        agent.join("\n")
    ));
    assert_eq!(
        shape,
        json!({
            "packet_bytes": 13, "added_bytes": 0,
            "model_calls": 3, "tool_calls": {"Bash": 1, "Grep": 1, "Read": 2},
            "read_commands": 1, "read_commands_output_bytes": 4,
            "read_calls": 2, "read_calls_output_bytes": 8, "files_read": 3,
            "read_paths": ["src/a.rs", "src/b.rs", "src/c.rs"], "refused": 1,
        })
    );
    for (key, count) in [
        ("packet_bytes", "13"),
        ("added_bytes", "0"),
        ("model_calls", "3"),
        ("tool_calls.Read", "2"),
        ("read_commands", "1"),
        ("read_commands_output_bytes", "4"),
        ("read_calls", "2"),
        ("read_calls_output_bytes", "8"),
        ("files_read", "3"),
        ("refused", "1"),
    ] {
        let value = common::telemetry::attribute(&span, &format!("cm.shape.{key}"));
        assert_eq!(value["intValue"], count, "{key}: {span}");
    }
    assert!(!common::telemetry::attribute(&span, "cm.shape.wall_ms").is_null());
}

#[test]
fn a_claude_read_with_no_result_leaves_out_its_own_output_and_no_more() {
    let blocks = |of: &str, id: &str, blocks: Value| json!({"type": of, "message": {"id": id, "model": "model-a", "content": blocks}});
    let read = json!({"type": "tool_use", "id": "read", "name": "Read",
        "input": {"file_path": "src/a.rs"}});
    let shell = json!({"type": "tool_use", "id": "shell", "name": "Bash",
        "input": {"command": "cat src/b.rs"}});
    let gave = |id: &str| json!([{"type": "tool_result", "tool_use_id": id, "content": ""}]);
    let calls = blocks("assistant", "reply-1", json!([read, shell]));
    let (reads, commands) = ("read_calls_output_bytes", "read_commands_output_bytes");
    for (answered, known, unknown) in [("read", reads, commands), ("shell", commands, reads)] {
        let result = blocks("user", "", gave(answered));
        let (shape, span) = claude(&format!(
            r#"mkdir -p "$folder"; printf '%s\n' '{calls}' '{result}' > "$folder/session-1.jsonl""#
        ));
        assert_eq!(shape[known], 0, "{shape}");
        assert_eq!(shape.get(unknown), None, "{shape}");
        let why = "a read has no recorded output";
        assert_eq!(shape["left_out"], json!({unknown: why}));
        assert_eq!(
            (&shape["read_calls"], &shape["read_commands"]),
            (&json!(1), &json!(1))
        );
        assert_eq!(shape["read_paths"], json!(["src/a.rs", "src/b.rs"]));
        let traced = common::telemetry::attribute(&span, &format!("cm.shape.{unknown}"));
        assert!(traced.is_null(), "{span}");
    }
}

#[test]
fn a_claude_run_without_a_transcript_says_why() {
    let why = "the Claude session has no transcript";
    let broken = "the Claude transcript could not be read: ";
    for (transcript, why) in [
        ("", why),
        // Another session's is not taken for it.
        (
            r#"mkdir -p "$folder"; echo '{}' > "$folder/other.jsonl""#,
            why,
        ),
        (
            r#"mkdir -p "$folder"; echo '{' > "$folder/session-1.jsonl""#,
            broken,
        ),
    ] {
        let (mut shape, span) = claude(transcript);
        let left_out = shape.as_object_mut().unwrap().remove("left_out").unwrap();
        assert_eq!(
            shape,
            json!({"packet_bytes": 13, "added_bytes": 0, "refused": 1})
        );
        assert_eq!(left_out.as_object().unwrap().len(), 3);
        for part in ["model_calls", "tool_calls", "reads"] {
            let said = left_out[part].as_str().unwrap();
            assert!(said.starts_with(why), "{part}: {said}");
        }
        assert!(common::telemetry::attribute(&span, "cm.shape.model_calls").is_null());
    }
}

#[test]
fn a_command_of_no_known_harness_keeps_its_time_and_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = r#"sleep 0.1; echo '{"ask":"decision"}' > .cm/result.json"#;
    let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
    assert!(out.status.success(), "{:?}", text(&out));
    let shape = shape(&api);
    assert_eq!(shape["packet_bytes"], 13);
    assert_eq!(
        shape["left_out"]["reads"],
        "cm can't tell which harness the command ran"
    );
    assert_eq!(shape.get("refused"), None);
    assert_eq!(
        shape["left_out"]["refused"],
        "the command printed no word of what was refused"
    );
}

/// A shared program the command started can hold its output open after it has ended.
#[test]
fn the_time_ends_with_the_command_and_not_with_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = r#"perl -MPOSIX -e 'POSIX::setsid() >= 0 or die $!;
        chdir ".cm" or die $!; open my $f, ">", "daemon" or die $!;
        print $f ": > left; sleep 4\n"; close $f;
        exec { "/bin/sh" } "kache-engine", "daemon", "run"' &
until [ -e .cm/left ]; do sleep 0.01; done
echo '{"ask":"decision"}' > .cm/result.json"#;
    let began = std::time::Instant::now();
    let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
    let whole = began.elapsed().as_millis() as u64;
    assert!(out.status.success(), "{:?}", text(&out));
    let wall = records(&tokens)[0]["shape"]["wall_ms"].as_u64().unwrap();
    assert!(whole >= 4000 && wall < whole - 2000, "{wall} of {whole}");
}

/// The line keeps the shape, so a run that could not be sent goes out later with it. A line
/// from before the shape or the write outcome was kept goes out without it.
#[test]
fn a_run_kept_in_the_outbox_goes_out_later_as_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "review", FILES);
    let head = change::branch(&work, &base, &[("src.txt", "changed\n")]);
    let claim = change::judging(reply("review", "claim-1", &base, FAR), &head);
    let old = json!({"epoch": "demo", "card": "card-1", "lane": "review", "launch": "old",
        "harness": "sh", "model": null, "effort": null, "session_id": null, "ended_at": 42,
        "usage": null, "cost_usd": null, "record": null,
        "delivery": {"id": "0".repeat(32), "client_version": "0.1.0", "generation": 1,
            "packet_hash": "ab", "pins": [], "input_tokens": null}});
    let spend = tokens.join("state/cm/spend.jsonl");
    std::fs::create_dir_all(spend.parent().unwrap()).unwrap();
    let mut planned = old.clone();
    planned["delivery"]["id"] = json!("1".repeat(32));
    planned["shape"] = json!({"packet_bytes": 13, "added_bytes": 123});
    std::fs::write(&spend, format!("{old}\n{planned}\n")).unwrap();
    let down = std::sync::atomic::AtomicBool::new(true);
    let api = api(claim, move |req, _| {
        if req.path.ends_with("/result") {
            return Some((200, receipt("judged")));
        }
        let first =
            req.path.ends_with("/runs") && down.swap(false, std::sync::atomic::Ordering::Relaxed);
        first.then(|| (503, problem("store", "down")))
    });
    let out = run(
        (&api.url, &tokens),
        &work,
        "review",
        &[],
        &format!("cat >/dev/null\n{ACCEPT}"),
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let push = cm_command()
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_STATE_HOME", tokens.join("state"))
        .args(["spend", "push", "--json"])
        .output()
        .unwrap();
    assert!(push.status.success(), "{:?}", text(&push));
    assert_eq!(text(&push).0.trim(), r#"{"stored":3,"unsent":0}"#);
    let sent: Vec<Value> = api
        .requests()
        .iter()
        .filter(|req| req.path.ends_with("/runs"))
        .map(Request::json)
        .collect();
    let [failed, before, legacy, later] = sent.as_slice() else {
        panic!("{sent:?}");
    };
    assert_eq!(before["launch"], "old");
    assert_eq!(before.get("shape"), None);
    assert_eq!(legacy["shape"], planned["shape"]);
    assert!(failed["shape"]["wall_ms"].is_u64(), "{failed}");
    assert_eq!(failed["shape"]["added_write"], "complete");
    assert_eq!(failed, later);
    assert_eq!(records(&tokens)[2]["shape"], failed["shape"]);
}
