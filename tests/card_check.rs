//! Check an unregistered draft against a different repository's history.
#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

use common::{StandIn, cm_command, commit, problem, repository, sh, text, token, tool};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const DRAFT: &str = "+++\nname = 'cmrn:demo:card/topic-2'\ntitle = 'Draft'\nclasses = ['change']\nrepo = 'O/R'\n+++\nUncommitted café.\r\n";
const PACKET: &str = "Read the target.\nGive a verdict.\n";
const USAGE: &str = r#"{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4}"#;
const ACCEPT: &str = r#"{"verdict":"accept","findings":[],"blocked":null}"#;
const FIX: &str =
    r#"{"verdict":"fix","findings":[{"row":"one","text":"revise this"}],"blocked":null}"#;
const CHECKS: &str = "/v1/epochs/demo/checks";

fn hash(text: &str) -> String {
    Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn made() -> Value {
    json!({"check":"check1","packet":PACKET,"hash":hash(PACKET),"pins":[{"reference":"rule/test@rev","hash":"01"}],
        "engine":{"harness":"codex-exec","model":"test-model","effort":"high"}})
}

fn api() -> StandIn {
    check_api(made())
}

fn engine_api(harness: &str) -> StandIn {
    let mut reply = made();
    reply["engine"]["harness"] = json!(harness);
    check_api(reply)
}

fn check_api(reply: Value) -> StandIn {
    StandIn::start(move |_, n| match n {
        0 => (200, reply.to_string()),
        1 => (
            200,
            json!({"line":"topic","refusals":2,"limit":5,"checks":[]}).to_string(),
        ),
        _ => (400, problem("bad_request", "extra request")),
    })
}

fn failed_delivery() -> StandIn {
    StandIn::start(|_, n| match n {
        0 => (200, made().to_string()),
        _ => (503, problem("store", "try later")),
    })
}

struct Draft {
    root: tempfile::TempDir,
    at: String,
    old: String,
    tip: String,
}

impl Draft {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        let cards = repository(dir, &[("drafts/topic.md", "committed text")]);
        let at = sh(&cards, &["rev-parse", "HEAD"]);
        fs::write(cards.join("drafts/topic.md"), DRAFT).unwrap();
        let target = repository(&dir.join("target"), &[("marker", "old")]);
        let old = sh(&target, &["rev-parse", "HEAD"]);
        let tip = commit(&target, &[("marker", "new")], "advance");
        let origin = dir.join("target/origin.git");
        common::github(dir, &dir.join("github"), "o/r", &origin);
        token(dir, "demo", "read", None);
        token(dir, "demo", "admit", None);
        token(dir, "demo", "plan", None);
        fs::create_dir(dir.join("scratch")).unwrap();
        fs::write(
            dir.join("settings.toml"),
            format!(
                r#"
[repositories]
'o/cards' = '{0}/origin.git'
[harnesses]
codex-exec = ['{0}/codex', 'exec', '--model={{model}}', 'effort={{effort}}', '-']
claude-print = ['{0}/claude', '-p', '--model={{model}}', '--effort={{effort}}']
[lanes.destination]
[lanes.preflight]
"#,
                dir.display()
            ),
        )
        .unwrap();
        tool(
            dir,
            "codexbar",
            r#"
echo "$* ${CLAUDE_CONFIG_DIR:-}" >> "$OUT/gauge"
echo "$CODEX_HOME" > "$OUT/gauge-home"
printf '[{"usage":{"secondary":{"usedPercent":%s,"resetsAt":"2099-01-01T00:00:00Z"}}}]\n' "${USED:-10}"
"#,
        );
        fs::create_dir(dir.join(".claude-judge")).unwrap();
        tool(
            dir,
            "claude",
            r#"
if [ "$*" = "auth status" ]; then exit 2; fi
echo "$CLAUDE_CONFIG_DIR" > "$OUT/profile"
exec "$OUT/codex" "$@"
"#,
        );
        tool(
            dir,
            "codex",
            r#"
set -eu
if [ "$*" = "login status" ]; then exit 2; fi
if test -f "$CODEX_HOME/AGENTS.md"; then touch "$OUT/personal"; fi
echo "$CODEX_HOME" > "$OUT/agent-home"
pwd > "$OUT/checkout"
if test "${INTERRUPT:-}" = yes; then
    kill -INT "$PPID"
    sleep 10
fi
git rev-parse HEAD > "$OUT/head"
if git symbolic-ref -q HEAD; then exit 11; else test "$?" = 1; fi
test ! -e .cm/claim.json
test ! -e .cm/result.json
test -z "$(git status --porcelain)"
cat marker > "$OUT/marker"
cat > "$OUT/stdin"
cmp .cm/packet.md "$OUT/stdin"
cp .cm/result.schema.json "$OUT/schema"
echo "$@" > "$OUT/args"
if test -d .codex; then cat .codex/rules/cm.rules > "$OUT/rules"; fi
if test -n "$RESULT"; then echo "$RESULT" > .cm/result.json; fi
if test "$1" = -p; then
    session='{"type":"system","session_id":"session-2"}'
    events='{"type":"assistant","message":{"content":[{"type":"tool_use","id":"git","name":"Bash","input":{"command":"git rev-parse HEAD"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"git","is_error":false}]}}'
    counts='{"type":"result","usage":{"input_tokens":3,"cache_creation_input_tokens":10,"cache_read_input_tokens":8,"output_tokens":4}}'
else
    session='{"type":"thread.started","thread_id":"thread-1"}'
    events='{"type":"item.completed","item":{"type":"command_execution","command":"git rev-parse HEAD","exit_code":0}}'
    counts="$CODEX_COUNTS"
fi
printf '%s\n' "${SESSION-$session}" "${EVENTS-$events}" "${COUNTS-$counts}"
if test "${INTERRUPT:-}" = after; then
    kill -TERM "$PPID"
    sleep 10
fi
if test "${LOSE_PLAN:-}" = yes; then mv "$OUT/demo/@plan.jwt" "$OUT/aside"; fi
if test "${DENY_CLEANUP:-}" = yes; then
    mkdir locked
    touch locked/file
    chmod 500 locked
fi
if test "${STATUS:-0}" != 0; then
    echo '{"type":"turn.failed","error":{"message":"provider refused"}}'
fi
exit "${STATUS:-0}"
"#,
        );
        Self { root, at, old, tip }
    }

    fn command(&self, api: &StandIn, result: &str) -> Command {
        let dir = self.root.path();
        api.quota();
        let mut cmd = cm_command();
        cmd.current_dir(dir)
            .env("HOME", dir)
            .env("CODEX_HOME", dir.join("codex-home"))
            .env_remove("CODEX_SQLITE_HOME")
            .env(
                "PATH",
                format!("{}:{}", dir.display(), std::env::var("PATH").unwrap()),
            )
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("XDG_STATE_HOME", dir.join("state"))
            .env("CLAUDE_CONFIG_DIR", "inherited")
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", dir)
            .env("TMPDIR", dir.join("scratch"))
            .env("OUT", dir)
            .env("RESULT", result)
            .env_remove("SESSION")
            .env_remove("EVENTS")
            .env_remove("COUNTS")
            .env(
                "CODEX_COUNTS",
                format!(r#"{{"type":"turn.completed","usage":{USAGE}}}"#),
            )
            .args([
                "--epoch",
                "demo",
                "card",
                "check",
                "work/drafts/topic.md",
                "--at",
                &self.at,
                "--settings",
                "settings.toml",
                "--lane",
                "destination",
            ]);
        cmd
    }

    fn read(&self, name: &str) -> String {
        fs::read_to_string(self.root.path().join(name)).unwrap()
    }

    fn cleaned(&self) {
        let dir = self.root.path();
        assert_eq!(fs::read_dir(dir.join("scratch")).unwrap().count(), 0);
        if dir.join("checkout").exists() {
            assert!(!Path::new(self.read("checkout").trim()).exists());
        }
        assert_eq!(self.read("work/drafts/topic.md"), DRAFT);
    }

    fn saved(&self, out: &std::process::Output) -> Value {
        self.cleaned();
        let error = text(out).1;
        let entries = fs::read_dir(self.root.path().join("state/cm/demo/checks"))
            .unwrap_or_else(|e| panic!("{e}: {error}"))
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 1, "{error}");
        let path = &entries[0];
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        assert!(error.contains(&path.display().to_string()), "{error}");
        assert!(error.contains("check1"), "{error}");
        let report: Value =
            serde_json::from_slice(&fs::read(path.join("report.json")).unwrap()).unwrap();
        assert_eq!(report["epoch"], "demo");
        assert_eq!(report["check"], "check1");
        assert_eq!(
            fs::read_to_string(path.join("result.json")).unwrap().trim(),
            FIX
        );
        report
    }

    fn sent(&self, api: &StandIn, base: &str) -> Value {
        self.cleaned();
        let requests = api.other_requests();
        assert_eq!(requests.len(), 2);
        for request in &requests {
            common::quota::assert_scope(request, "plan");
        }
        for request in api.requests().iter().filter(|r| r.quota_read()) {
            common::quota::assert_scope(
                request,
                if request.method == "POST" {
                    "admit"
                } else {
                    "read"
                },
            );
        }
        assert_eq!(api.admissions().len(), 1);
        for r in &requests {
            assert_eq!(r.method, "POST");
            assert!(r.header("authorization").is_some());
        }
        assert_eq!(requests[0].path, CHECKS);
        assert_eq!(
            requests[0].json(),
            json!({
                "lane":"destination","base":base,
                "file":{"commit":self.at,"path":"drafts/topic.md","text":DRAFT,"hash":hash(DRAFT)}
            })
        );
        assert_eq!(requests[1].path, format!("{CHECKS}/check1/verdict"));
        assert_eq!(self.read("head").trim(), base);
        assert_eq!(self.read("stdin"), PACKET);
        requests[1].json()
    }
}

#[test]
fn draft_quota_reads_inherit_the_commands_trace() {
    use common::telemetry;
    for otlp in [None, Some(telemetry::collector())] {
        let (draft, api) = (Draft::new(), api());
        let mut command = draft.command(&api, ACCEPT);
        telemetry::inherit(&mut command, otlp.as_ref());
        let out = command.output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(api.admissions().len(), 1);
        telemetry::check_inherited(&api.requests(), otlp.as_ref());
    }
}

#[test]
fn accepts_disk_bytes_at_the_requested_base() {
    let (draft, api) = (Draft::new(), api());
    let journals = draft.root.path().join("codex-home/sessions");
    fs::create_dir_all(&journals).unwrap();
    fs::write(draft.root.path().join("codex-home/AGENTS.md"), "personal").unwrap();
    fs::write(journals.join("rollout-date-thread-1.jsonl"), r#"{"type":"session_meta","payload":{"id":"thread-1"}}
{"type":"turn_context","payload":{"turn_id":"check-turn","model":"actual-check","effort":"medium"}}"#).unwrap();
    let out = draft
        .command(&api, ACCEPT)
        .args(["--base", &draft.old])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(draft.read("gauge").trim(), "usage --provider codex --json");
    assert_eq!(
        Path::new(draft.read("gauge-home").trim()),
        draft.root.path().join("codex-home")
    );
    assert!(!draft.root.path().join("personal").exists());
    assert_eq!(
        fs::read_dir(draft.root.path().join("state/cm/demo/checks"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(text(&out).0, "accept\ntopic: 2/5 refusals\n");
    assert_eq!(
        draft.sent(&api, &draft.old),
        json!({"verdict":"accept","findings":[],
        "session":"thread-1","usage":serde_json::from_str::<Value>(USAGE).unwrap()})
    );
    let state = draft.root.path().join("state");
    let rows = common::attempts(&state);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row["stage"], "draft");
    assert_eq!(row["check"], "check1");
    assert!(row["launch"].is_null() && row["card"].is_null());
    assert_eq!(row["packet_sha256"], hash(PACKET));
    let reply = made();
    assert_eq!(row["pins"], reply["pins"]);
    assert_eq!(row["requested"], reply["engine"]);
    assert_eq!(row["outcome"], json!({"exit":0}));
    assert_eq!(row["evidence"]["thread_id"], "thread-1");
    assert_eq!(row["evidence"]["model"], "actual-check");
    assert_eq!(row["evidence"]["effort"], "medium");
    assert_eq!(row["evidence"]["usage"]["input_tokens"], 21);
    assert!(!state.join("cm/spend.jsonl").exists());
    assert_eq!(draft.read("marker"), "old");
    assert_eq!(
        draft.read("args").trim(),
        "exec --json --output-last-message .cm/result.json --output-schema .cm/result.schema.json --model=test-model effort=high -"
    );
    let schema: Value = serde_json::from_str(&draft.read("schema")).unwrap();
    assert_eq!(
        schema["properties"]["verdict"]["enum"],
        json!(["accept", "fix"])
    );
    assert_eq!(
        schema["required"],
        json!(["verdict", "findings", "blocked"])
    );
}

#[test]
fn the_attempt_keeps_the_repository_only_on_the_imported_pin() {
    let draft = Draft::new();
    let mut reply = made();
    reply["pins"] = json!([
        {"reference":"rule/imported@rev","hash":"02","repository":"o/recipes"},
        {"reference":"rule/test@rev","hash":"01"}
    ]);
    let api = check_api(reply.clone());
    let out = draft.command(&api, ACCEPT).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(draft.sent(&api, &draft.tip)["verdict"], "accept");
    let rows = common::attempts(&draft.root.path().join("state"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["pins"], reply["pins"]);
}

#[test]
fn the_judge_never_starts_for_an_unknown_pin_field() {
    let draft = Draft::new();
    let mut reply = made();
    reply["pins"][0]["extra"] = json!(true);
    let api = check_api(reply);
    let out = draft.command(&api, ACCEPT).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("$.pins[0].extra"), "{:?}", text(&out));
    assert_eq!(api.other_requests().len(), 1);
    assert!(!draft.root.path().join("checkout").exists());
    draft.cleaned();
}

#[test]
fn the_judge_gets_the_permissions_of_the_configured_lane_table() {
    let (draft, api) = (Draft::new(), api());
    let dir = draft.root.path();
    let settings = draft
        .read("settings.toml")
        .replace("'effort={effort}'", "'effort={effort}', '{permissions}'");
    fs::write(dir.join("settings.toml"), settings).unwrap();
    let missing = draft.command(&api, ACCEPT).output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    let error = text(&missing).1;
    for said in [
        "settings.toml asks for {permissions}, ",
        "config/permissions.toml: No such file",
        "with --lanes <file>",
    ] {
        assert!(error.contains(said), "{said}: {error}");
    }
    assert!(api.requests().is_empty());
    draft.cleaned();
    fs::create_dir_all(dir.join("config/cm")).unwrap();
    fs::write(
        dir.join("config/permissions.toml"),
        "allow = ['Running the tests.']\nlook_at = [['git', 'push']]\n",
    )
    .unwrap();
    let api = self::api();
    let out = draft.command(&api, ACCEPT).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let args = draft.read("args");
    assert!(args.contains("- Running the tests."), "{args}");
    assert!(draft.read("rules").contains("[\"git\",\"push\"]"));
}

/// No user config, as on a machine that only drafts cards.
#[test]
fn the_named_lane_table_gives_the_permissions_and_the_preflight_lane() {
    let draft = Draft::new();
    let dir = draft.root.path();
    let settings = (draft.read("settings.toml"))
        .replace("'effort={effort}'", "'effort={effort}', '{permissions}'")
        .replace("lanes.preflight", "lanes.inspect");
    fs::write(dir.join("settings.toml"), settings).unwrap();
    fs::create_dir_all(dir.join("cards/lanes")).unwrap();
    let permissions = dir.join("cards/permissions.toml");
    fs::write(&permissions, "allow = ['Running the tests.']\n").unwrap();
    let table = |lane: &str| {
        format!(
            "[files]\n[[lanes]]\nworker = 'person'\nkit = false\nlane = {{ name = '{lane}', \
             asks = 1, preflight = 'inspect', after = [], adopts = false }}\n"
        )
    };
    let check = |harness| {
        let api = engine_api(harness);
        let mut command = draft.command(&api, ACCEPT);
        let out = command.args(["--lanes", "cards/lanes/lanes.toml"]).output();
        (out.unwrap(), api)
    };
    // What is wrong with the table is said before a check is used up, whatever the judge.
    let refused = |said: &str| {
        let (out, api) = check("codex-exec");
        assert_eq!(out.status.code(), Some(2));
        assert!(text(&out).1.contains(said), "{said}: {:?}", text(&out));
        assert!(api.requests().is_empty());
        draft.cleaned();
    };
    refused("cards/lanes/lanes.toml: No such file");
    fs::write(dir.join("cards/lanes/lanes.toml"), table("elsewhere")).unwrap();
    refused("no row for lane destination");
    fs::write(dir.join("cards/lanes/lanes.toml"), table("destination")).unwrap();

    let (out, api) = check("codex-exec");
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(draft.read("args").contains("- Running the tests."));
    draft.sent(&api, &draft.tip);
    let (out, api) = check("claude-print");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        draft.read("profile").trim(),
        dir.join(".claude-judge").to_str().unwrap()
    );
    draft.sent(&api, &draft.tip);
    assert!(!dir.join("config").exists());

    fs::remove_file(&permissions).unwrap();
    refused("cards/permissions.toml: No such file");
}

#[test]
fn check_shows_the_kind_of_the_draft_it_sent() {
    let draft = Draft::new();
    let file = DRAFT.replacen("+++\n", "+++\nkind = 'eval'\n", 1);
    fs::write(draft.root.path().join("work/drafts/topic.md"), &file).unwrap();
    for json in [false, true] {
        let api = api();
        let mut cmd = draft.command(&api, ACCEPT);
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(api.other_requests()[0].json()["file"]["text"], file);
        if json {
            assert_eq!(
                serde_json::from_slice::<Value>(&out.stdout).unwrap()["promise"],
                "eval"
            );
        } else {
            assert_eq!(text(&out).0, "accept\nkind=eval\ntopic: 2/5 refusals\n");
        }
    }
}

#[test]
fn fix_at_main_prints_every_finding_and_the_returned_count() {
    let (draft, api) = (Draft::new(), api());
    let findings = json!([{"row":"one","text":"first"},{"row":"new","text":"second"}]);
    let result = json!({"verdict":"fix","findings":findings,"blocked":null});
    let out = draft.command(&api, &result.to_string()).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "fix\none: first\nnew: second\ntopic: 2/5 refusals\n"
    );
    assert_eq!(draft.sent(&api, &draft.tip)["findings"], findings);
    assert_eq!(api.other_requests()[1].json()["verdict"], "fix");
    assert_eq!(draft.read("marker"), "new");
}

#[test]
fn codex_draft_verdicts_need_a_command_exit() {
    let request = r#"{"type":"item.started","item":{"type":"command_execution","command":"check private-marker"}}"#;
    let failed = r#"{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":-1,"aggregated_output":"spawn failed: check private-marker"}}"#;
    check_command_evidence(
        "codex-exec",
        "thread-1",
        &[request, ""],
        &format!("{request}\n{failed}"),
        r#"{"type":"item.completed","item":{"type":"command_execution","command":"git symbolic-ref -q HEAD","status":"failed","exit_code":1}}"#,
    );
}

#[test]
fn claude_draft_verdicts_need_a_matching_bash_result() {
    let request = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"a","name":"Bash","input":{"command":"check private-marker"}}]}}"#;
    let other = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"b","is_error":false}]}}"#;
    let failed = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"a","is_error":true,"content":"spawn failed: check private-marker"}]}}"#;
    check_command_evidence(
        "claude-print",
        "session-2",
        &[request, "", &format!("{request}\n{other}")],
        &format!("{request}\n{failed}"),
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"git","name":"Bash","input":{"command":"git symbolic-ref -q HEAD"}}]}}
{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"git","is_error":true,"content":"Exit code 1"}]}}"#,
    );
}

fn check_command_evidence(
    harness: &str,
    session: &str,
    incomplete: &[&str],
    failed: &str,
    exited: &str,
) {
    let draft = Draft::new();
    let missing = "no command result in the event stream";
    for (events, why) in incomplete
        .iter()
        .map(|&events| (events, missing))
        .chain([(failed, "command failed to start")])
    {
        let reason = format!("{harness}: no command ran: {why}");
        for result in [ACCEPT, FIX] {
            for json in [false, true] {
                let api = engine_api(harness);
                let mut cmd = draft.command(&api, result);
                if json {
                    cmd.arg("--json");
                }
                let out = cmd.env("EVENTS", events).output().unwrap();
                assert_eq!(out.status.code(), Some(2), "{events}: {:?}", text(&out));
                assert_eq!(
                    draft.sent(&api, &draft.tip),
                    json!({"blocked":reason,"findings":[],"session":session,
                        "usage":serde_json::from_str::<Value>(USAGE).unwrap()})
                );
                if json {
                    assert_eq!(
                        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
                        json!({"blocked":reason,"verdict":null,"findings":[],"line":"topic","refusals":2,"limit":5})
                    );
                } else {
                    assert_eq!(
                        text(&out).0,
                        format!("blocked: {reason}\ntopic: 2/5 refusals\n")
                    );
                }
            }
        }
    }

    // The checkout is detached, so git symbolic-ref ran and exited 1.
    let api = engine_api(harness);
    let out = draft
        .command(&api, FIX)
        .env("EVENTS", exited)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{:?}", text(&out));
    let body = draft.sent(&api, &draft.tip);
    assert_eq!(body["verdict"], "fix");
    assert_eq!(
        body["findings"],
        json!([{"row":"one","text":"revise this"}])
    );
}

#[test]
fn blocked_sends_only_the_reason_with_claude_session_and_usage() {
    let (draft, api) = (Draft::new(), engine_api("claude-print"));
    let result =
        json!({"verdict":"fix","findings":[{"row":"new","text":"ignored"}],"blocked":"no tools"});
    let out = draft
        .command(&api, &result.to_string())
        .arg("--json")
        .env("EVENTS", "")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    let profile = draft.root.path().join(".claude-judge");
    assert_eq!(draft.read("profile").trim(), profile.to_str().unwrap());
    assert_eq!(
        draft.read("gauge").trim(),
        format!(
            "usage --provider claude --source cli --json {}",
            profile.display()
        )
    );
    assert_eq!(
        draft.read("args").trim(),
        "-p --model=test-model --effort=high --output-format stream-json --verbose"
    );
    assert_eq!(
        draft.sent(&api, &draft.tip),
        json!({"blocked":"no tools","findings":[],
        "session":"session-2","usage":serde_json::from_str::<Value>(USAGE).unwrap()})
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({"blocked":"no tools","verdict":null,"findings":[],"line":"topic","refusals":2,"limit":5})
    );
}

#[test]
fn no_verdict_after_a_failed_or_incomplete_run() {
    let draft = Draft::new();
    for (result, status, session, why) in [
        ("", "0", "{}", "no result"),
        ("{}", "0", "{}", "does not match"),
        (ACCEPT, "0", "{}", "no session"),
        (ACCEPT, "7", r#"{"session_id":"s"}"#, "7"),
    ] {
        let api = api();
        let out = draft
            .command(&api, result)
            .env("EVENTS", "")
            .env("STATUS", status)
            .env("SESSION", session)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        assert!(text(&out).1.contains(why), "{:?}", text(&out));
        assert_eq!(api.other_requests().len(), 1);
        assert!(draft.root.path().join("checkout").exists());
        draft.cleaned();
    }
}

#[test]
fn a_blocked_journal_directory_stops_the_judge_before_spawn() {
    let (draft, api) = (Draft::new(), api());
    let home = draft.root.path().join("codex-home");
    fs::create_dir(&home).unwrap();
    fs::write(home.join("sessions"), "keep").unwrap();
    let out = draft.command(&api, ACCEPT).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    let error = text(&out).1;
    assert!(
        error.contains("codex-home/sessions") && error.contains("File exists"),
        "{error}"
    );
    assert_eq!(draft.read("codex-home/sessions"), "keep");
    assert!(!draft.root.path().join("checkout").exists());
    draft.cleaned();
}

#[test]
fn interrupted_check_reaps_the_judge_without_reporting() {
    let (draft, api) = (Draft::new(), api());
    let out = draft
        .command(&api, ACCEPT)
        .env("INTERRUPT", "yes")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    assert!(text(&out).1.contains("interrupted"), "{:?}", text(&out));
    assert_eq!(api.other_requests().len(), 1);
    assert!(draft.root.path().join("checkout").exists());
    assert!(!draft.root.path().join("head").exists());
    let rows = common::attempts(&draft.root.path().join("state"));
    assert_eq!(rows[0]["outcome"], "cancelled");
    assert!(!Path::new(draft.read("agent-home").trim()).exists());
    draft.cleaned();
}

#[test]
fn source_problems_are_refusals_but_an_unknown_code_is_a_bad_reply() {
    let draft = Draft::new();
    let refused = |code: &'static str| {
        let api = StandIn::start(move |_, _| (409, problem(code, "cannot import")));
        let out = draft.command(&api, ACCEPT).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        assert_eq!(api.other_requests().len(), 1);
        assert!(!draft.root.path().join("checkout").exists());
        draft.cleaned();
        text(&out).1
    };
    for code in ["source_full", "source_owned", "source_unavailable"] {
        assert_eq!(
            refused(code),
            format!("cm: refused {code}: cannot import\n")
        );
    }
    let error = refused("source_unknown");
    assert!(error.contains("check_draft answered"), "{error}");
}

#[test]
fn check_limit_stops_before_the_judge() {
    let draft = Draft::new();
    let api = StandIn::start(|_, _| (409, problem("check_limit", "topic, by prior")));
    let out = draft.command(&api, ACCEPT).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(
        text(&out).1.contains("check_limit: topic, by prior"),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.other_requests().len(), 1);
    assert_eq!(api.other_requests()[0].path, CHECKS);
    assert!(!draft.root.path().join("gauge").exists());
    assert!(!draft.root.path().join("checkout").exists());
    draft.cleaned();
}

#[test]
fn refuses_a_changed_packet_and_does_not_repeat_a_failed_write() {
    let draft = Draft::new();
    let mut reply = made();
    reply["packet"] = json!("Changed");
    let bad = check_api(reply);
    let out = draft.command(&bad, ACCEPT).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("sha256"), "{:?}", text(&out));
    assert!(!draft.root.path().join("checkout").exists());
    assert_eq!(bad.requests().len(), 1);
    draft.cleaned();

    let failed = failed_delivery();
    let out = draft.command(&failed, FIX).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("try later"), "{:?}", text(&out));
    assert!(out.stdout.is_empty());
    let report = draft.saved(&out);
    assert_eq!(report["body"], draft.sent(&failed, &draft.tip));
    assert_eq!(report["body"]["verdict"], "fix");
    assert!(
        text(&out)
            .1
            .contains("/v1/epochs/demo/checks/check1/verdict")
    );
}

#[test]
fn retry_keeps_the_block_when_a_fix_had_no_command_result() {
    let draft = Draft::new();
    let api = failed_delivery();
    let out = draft.command(&api, FIX).env("EVENTS", "").output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    let report = draft.saved(&out);
    assert_eq!(report["body"], draft.sent(&api, &draft.tip));
    assert_eq!(
        report["body"]["blocked"],
        "codex-exec: no command ran: no command result in the event stream"
    );
    assert!(report["body"].get("verdict").is_none());
    assert_eq!(report["body"]["findings"], json!([]));
}

#[test]
fn help_explains_the_required_destination_and_reuse() {
    let missing = cm_command()
        .args([
            "card",
            "check",
            "draft.md",
            "--at",
            &"a".repeat(40),
            "--settings",
            "settings.toml",
        ])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(text(&missing).1.contains("--lane <LANE>"));
    let out = cm_command()
        .args(["card", "check", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let help = text(&out)
        .0
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for phrase in [
        "--lane <LANE>",
        "--lanes <LANES>",
        "newest check",
        "bytes and lane",
        "recipe revision",
        "skips preflight",
        "command result",
        "without spending a refusal",
        "check_limit",
        "read token lists accounts",
        "admit token",
        "provider-wide",
        "retry the verdict",
        "Exit 0",
        "Exit 1",
        "Exit 2",
    ] {
        assert!(help.contains(phrase), "{phrase} missing in {help}");
    }
}

#[test]
fn claude_uses_the_destination_preflight_mapping_and_requires_its_profile() {
    let draft = Draft::new();
    let dir = draft.root.path();
    fs::create_dir_all(dir.join("config/cm")).unwrap();
    fs::write(dir.join("config/cm/config.toml"), "lanes = 'custom.toml'").unwrap();
    let missing = engine_api("claude-print");
    let out = draft.command(&missing, ACCEPT).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    assert!(text(&out).1.contains("custom.toml"), "{:?}", text(&out));
    assert!(!dir.join("checkout").exists());
    draft.cleaned();

    fs::write(
        dir.join("config/cm/custom.toml"),
        r#"
[files]
[[lanes]]
worker = "person"
kit = false
lane = { name = "destination", asks = 1, preflight = "inspect", after = [], adopts = false }
"#,
    )
    .unwrap();
    let settings = draft
        .read("settings.toml")
        .replace("lanes.preflight", "lanes.inspect");
    fs::write(dir.join("settings.toml"), settings).unwrap();
    let api = engine_api("claude-print");
    let out = draft.command(&api, ACCEPT).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        draft.read("profile").trim(),
        dir.join(".claude-judge").to_str().unwrap()
    );
    draft.sent(&api, &draft.tip);
}

#[test]
fn keeps_completed_findings_on_interrupt_exit_missing_session_or_token() {
    for (key, value, why) in [
        ("INTERRUPT", "after", "interrupted"),
        ("STATUS", "7", "provider refused"),
        ("SESSION", "{}", "no session"),
        ("LOSE_PLAN", "yes", "plan.jwt"),
    ] {
        let (draft, api) = (Draft::new(), api());
        let out = draft
            .command(&api, FIX)
            .env("EVENTS", "")
            .env(key, value)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        assert!(out.stdout.is_empty());
        assert!(text(&out).1.contains(why), "{:?}", text(&out));
        assert_eq!(api.other_requests().len(), 1);
        let report = draft.saved(&out);
        let fields = report.get("body").unwrap_or(&report);
        assert_eq!(
            fields["usage"],
            serde_json::from_str::<Value>(USAGE).unwrap()
        );
        if key == "SESSION" {
            assert!(fields["session"].is_null());
        } else {
            assert_eq!(fields["session"], "thread-1");
        }
        assert_eq!(report.get("body").is_some(), key == "LOSE_PLAN");
    }
}

#[test]
fn failed_cleanup_names_the_checkout_and_keeps_the_judge_error() {
    let (draft, api) = (Draft::new(), api());
    let out = draft
        .command(&api, "")
        .env("STATUS", "7")
        .env("DENY_CLEANUP", "yes")
        .output()
        .unwrap();
    let path = fs::read_dir(draft.root.path().join("scratch"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let locked = path.join("locked");
    fs::set_permissions(locked, fs::Permissions::from_mode(0o700)).unwrap();
    let error = text(&out).1;
    assert_eq!(out.status.code(), Some(2), "{error}");
    for reason in [
        "could not remove draft checkout",
        path.to_str().unwrap(),
        "Permission denied",
        "exit status: 7",
        "provider refused",
    ] {
        assert!(error.contains(reason), "{error}");
    }
    assert_eq!(api.other_requests().len(), 1);
}

#[test]
fn claude_thinking_totals_are_independent_of_model_contributions() {
    let two_calls = include_str!("run_loop/claude/two-calls.jsonl");
    let subagent = include_str!("run_loop/claude/subagent.jsonl");
    for (stream, total, contribution, attempt_output, run_output) in
        [(two_calls, 0, 0, 158, 158), (subagent, 526, 641, 850, 1119)]
    {
        let (draft, api) = (Draft::new(), engine_api("claude-print"));
        let out = draft
            .command(&api, ACCEPT)
            .env("COUNTS", stream.lines().last().unwrap())
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let rows = common::attempts(&draft.root.path().join("state"));
        assert_eq!(rows.len(), 1);
        let evidence = &rows[0]["evidence"];
        assert_eq!(evidence["usage"]["output_tokens"], attempt_output);
        assert_eq!(evidence["usage"]["reasoning_output_tokens"], total);
        assert_eq!(
            evidence["model_usage"]["claude-haiku-5-5"]["reasoning_output_tokens"],
            contribution
        );
        let sent = draft.sent(&api, &draft.tip);
        assert_eq!(sent["usage"]["output_tokens"], run_output);
        assert!(sent["usage"].get("reasoning_output_tokens").is_none());
    }
}

#[test]
fn draft_admission_expires_while_capture_is_blocked() {
    use std::io::Read;
    use time::{Duration, OffsetDateTime};

    let (draft, api) = (Draft::new(), api());
    let dir = draft.root.path();
    fs::create_dir_all(dir.join("state/cm")).unwrap();
    fs::write(dir.join("state/cm/attempts"), b"occupied").unwrap();
    let (stderr, mut reader, padding) = common::full_stderr();
    let expiry = OffsetDateTime::now_utc() + Duration::seconds(5);
    api.on_quota(move |req, _| {
        (
            200,
            if req.method == "GET" {
                common::quota::accounts(&["codex"])
            } else {
                common::quota::grant("codex", expiry.unix_timestamp() as u64)
            },
        )
    });
    let child = draft
        .command(&api, ACCEPT)
        .stdout(std::process::Stdio::piped())
        .stderr(stderr)
        .spawn()
        .unwrap();
    // Leave the capture diagnostic blocked until the permission has expired.
    if let Ok(delay) = std::time::Duration::try_from(expiry - OffsetDateTime::now_utc()) {
        std::thread::sleep(delay);
    }
    let mut output = Vec::new();
    reader.read_to_end(&mut output).unwrap();
    let out = child.wait_with_output().unwrap();
    let log = std::str::from_utf8(&output[padding..]).unwrap();
    assert!(
        log.contains("could not record harness attempt start"),
        "{log}"
    );
    assert_eq!(out.status.code(), Some(2), "{log}");
    assert!(log.contains("permission expired"), "{log}");
    assert!(!dir.join("checkout").exists());
    assert_eq!(api.other_requests().len(), 1);
    assert_eq!(draft.read("gauge").lines().count(), 1);
    draft.cleaned();
}

#[test]
fn disconnected_capture_diagnostics_do_not_stop_draft_delivery() {
    let (draft, api) = (Draft::new(), api());
    let journals = draft.root.path().join("codex-home/sessions");
    fs::create_dir_all(&journals).unwrap();
    fs::write(journals.join("thread-1.jsonl"), b"{").unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = draft
        .command(&api, ACCEPT)
        .stderr(writer)
        .env(
            "COUNTS",
            format!(
                r#"{{"type":"turn.completed","usage":{USAGE}}}
{{"type":"turn.failed","usage":{USAGE}}}"#
            ),
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(draft.sent(&api, &draft.tip)["verdict"], "accept");
    let rows = common::attempts(&draft.root.path().join("state"));
    assert_eq!(rows[0]["evidence"]["usage"]["input_tokens"], 21);
}

#[test]
fn contradictory_turns_and_settings_never_resolve_to_a_pair() {
    for (start, end, extra) in [
        (
            r#"{"type":"turn.started","turn_id":"a","model":"m","effort":"high"}"#,
            r#"{"type":"turn.completed","turn_id":"b"}"#,
            "",
        ),
        (
            "",
            r#"{"type":"turn.completed","model":"m","effort":"high","usage":{"model":"n","reasoning_effort":"low"}}"#,
            "",
        ),
        (
            "",
            r#"{"type":"turn.completed","model":"m","effort":"high"}"#,
            r#"{"type":"turn_context","payload":{"turn_id":"a","model":"m","effort":"high"}}
{"type":"turn_context","payload":{"turn_id":"a","model":"n","effort":"low"}}"#,
        ),
    ] {
        let (draft, api) = (Draft::new(), api());
        let journals = draft.root.path().join("codex-home/sessions");
        fs::create_dir_all(&journals).unwrap();
        fs::write(
            journals.join("thread-1.jsonl"),
            format!(
                "{}\n{extra}",
                r#"{"type":"session_meta","payload":{"id":"thread-1"}}"#
            ),
        )
        .unwrap();
        let out = draft
            .command(&api, ACCEPT)
            .env("COUNTS", format!("{start}\n{end}"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let rows = common::attempts(&draft.root.path().join("state"));
        let evidence = &rows[0]["evidence"];
        assert!(
            evidence["model"].is_null() && evidence["effort"].is_null(),
            "{evidence}"
        );
    }
}

#[test]
fn conflicting_final_kinds_keep_partial_usage_and_warn_once() {
    let (draft, api) = (Draft::new(), api());
    let out = draft
        .command(&api, ACCEPT)
        .env(
            "COUNTS",
            r#"{"usage":{"input_tokens":7}}
{"type":"turn.failed"}
{"type":"turn.failed"}
{"type":"turn.completed"}"#,
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let rows = common::attempts(&draft.root.path().join("state"));
    assert_eq!(rows[0]["evidence"]["usage"]["input_tokens"], 7);
    assert_eq!(
        text(&out)
            .1
            .matches("conflicting harness final reports")
            .count(),
        1
    );
}

#[test]
fn five_hour_hold_prevents_a_draft_judge_launch() {
    let draft = Draft::new();
    let dir = draft.root.path();

    let detail = "codex 5-hour gauge: 100%";
    tool(dir, "codexbar", common::FULL_FIVE_HOUR);
    let api = engine_api("codex-exec");
    let out = draft.command(&api, ACCEPT).output().unwrap();
    let err = text(&out).1;
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains(detail) && !err.contains("weekly gauge"),
        "{err}"
    );
    assert!(!dir.join("state/cm/attempts").exists());
    assert!(!dir.join("checkout").exists());
    assert_eq!(api.other_requests().len(), 1);
    draft.cleaned();
}

#[test]
fn a_check_judges_on_the_second_listed_account_while_the_first_is_held() {
    let draft = Draft::new();
    let dir = draft.root.path();
    fs::create_dir(dir.join(".claude-spent")).unwrap();
    tool(
        dir,
        "codexbar",
        r#"
case "$CLAUDE_CONFIG_DIR" in
    */.claude-spent) used=90 ;;
    *) used=$USED ;;
esac
printf '[{"usage":{"secondary":{"usedPercent":%s}}}]\n' "$used"
"#,
    );
    let check = |used| {
        let api = engine_api("claude-print");
        let out = draft
            .command(&api, ACCEPT)
            .env("USED", used)
            .output()
            .unwrap();
        (api, out)
    };
    let (api, out) = check("95");
    let err = text(&out).1;
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains("claude:spent weekly gauge: 90% weekly")
            && err.contains("claude:judge weekly gauge: 95% weekly"),
        "{err}"
    );
    assert!(!dir.join("checkout").exists());
    assert_eq!(api.other_requests().len(), 1);
    draft.cleaned();

    let (_api, out) = check("89");
    assert!(out.status.success(), "{:?}", text(&out));
    let profile = dir.join(".claude-judge");
    assert_eq!(draft.read("profile").trim(), profile.to_str().unwrap());
}

#[test]
fn signed_out_check_stops_before_judging() {
    let draft = Draft::new();
    let dir = draft.root.path();
    tool(dir, "codexbar", "exit 1");
    tool(dir, "claude", r#"echo '{"loggedIn":false}'"#);
    let api = engine_api("claude-print");
    let out = draft.command(&api, ACCEPT).output().unwrap();
    let err = text(&out).1;
    assert!(
        !out.status.success()
            && err.contains("signed out")
            && err.contains("CLAUDE_CONFIG_DIR=~/.claude-judge claude auth login"),
        "{err}"
    );
    assert!(!dir.join("checkout").exists());
    assert_eq!(api.other_requests().len(), 1);
    draft.cleaned();
}

#[test]
fn late_worker_refusal_stops_draft_before_spawn() {
    let (draft, api) = (Draft::new(), api());
    let dir = draft.root.path();
    common::quota::refuse_during_admit(
        &api,
        &dir.join("state/cm/demo"),
        &dir.join("settings.toml"),
        "Retry",
    );
    let out = draft.command(&api, ACCEPT).output().unwrap();
    let err = text(&out).1;
    assert!(err.contains("codex refused during setup"), "{err}");
    assert!(!out.status.success());
    assert!(!dir.join("checkout").exists());
    assert_eq!(api.other_requests().len(), 1);
    draft.cleaned();
}
