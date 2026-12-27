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
        token(dir, "demo", "plan", None);
        fs::create_dir(dir.join("scratch")).unwrap();
        fs::write(
            dir.join("settings.toml"),
            format!(
                r#"
[repositories]
'o/cards' = '{0}/origin.git'
[harnesses]
codex-exec = ['{0}/codex', 'exec', '--json', '--model={{model}}', 'effort={{effort}}', '-']
claude-print = ['{0}/claude', '-p', '--model={{model}}', '--effort={{effort}}']
[lanes.destination]
profiles = ['wrong']
[lanes.preflight]
profiles = ['judge']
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
pwd > "$OUT/checkout"
if test "${INTERRUPT:-}" = yes; then
    kill -INT "$PPID"
    sleep 10
fi
git rev-parse HEAD > "$OUT/head"
git symbolic-ref -q HEAD && exit 11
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
echo "$SESSION"
echo "$COUNTS"
if test "${INTERRUPT:-}" = after; then
    kill -TERM "$PPID"
    sleep 10
fi
if test "${LOSE_PLAN:-}" = yes; then mv "$OUT/demo/plan.jwt" "$OUT/aside"; fi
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
        let mut cmd = cm_command();
        cmd.current_dir(dir)
            .env("HOME", dir)
            .env("CODEX_HOME", dir.join("codex-home"))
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
            .env(
                "SESSION",
                r#"{"type":"thread.started","thread_id":"thread-1"}"#,
            )
            .env(
                "COUNTS",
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
        let requests = api.requests();
        assert_eq!(requests.len(), 2);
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
fn accepts_disk_bytes_at_the_requested_base() {
    let (draft, api) = (Draft::new(), api());
    let journals = draft.root.path().join("codex-home/sessions");
    fs::create_dir_all(&journals).unwrap();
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
        "exec --output-last-message .cm/result.json --output-schema .cm/result.schema.json --json --model=test-model effort=high -"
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
    assert_eq!(api.requests().len(), 1);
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
    assert_eq!(api.requests()[1].json()["verdict"], "fix");
    assert_eq!(draft.read("marker"), "new");
}

#[test]
fn blocked_sends_only_the_reason_with_claude_session_and_usage() {
    let (draft, api) = (Draft::new(), engine_api("claude-print"));
    let result =
        json!({"verdict":"fix","findings":[{"row":"new","text":"ignored"}],"blocked":"no tools"});
    let counts = json!({"usage":{"input_tokens":3,"cache_creation_input_tokens":10,
        "cache_read_input_tokens":8,"output_tokens":4}});
    let out = draft
        .command(&api, &result.to_string())
        .arg("--json")
        .env("SESSION", r#"{"session_id":"session-2"}"#)
        .env("COUNTS", counts.to_string())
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
        "-p --model=test-model --effort=high"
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
            .env("STATUS", status)
            .env("SESSION", session)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        assert!(text(&out).1.contains(why), "{:?}", text(&out));
        assert_eq!(api.requests().len(), 1);
        assert!(draft.root.path().join("checkout").exists());
        draft.cleaned();
    }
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
    assert_eq!(api.requests().len(), 1);
    assert!(draft.root.path().join("checkout").exists());
    assert!(!draft.root.path().join("head").exists());
    let rows = common::attempts(&draft.root.path().join("state"));
    assert_eq!(rows[0]["outcome"], "cancelled");
    draft.cleaned();
}

#[test]
fn source_problems_are_refusals_but_an_unknown_code_is_a_bad_reply() {
    let draft = Draft::new();
    let refused = |code: &'static str| {
        let api = StandIn::start(move |_, _| (409, problem(code, "cannot import")));
        let out = draft.command(&api, ACCEPT).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        assert_eq!(api.requests().len(), 1);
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
    assert_eq!(api.requests().len(), 1);
    assert_eq!(api.requests()[0].path, CHECKS);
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

    let failed = StandIn::start(|_, n| match n {
        0 => (200, made().to_string()),
        _ => (503, problem("store", "try later")),
    });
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
        "check_limit",
        "weekly gauge",
        "profile",
        "retry the verdict",
        "Exit 0",
        "Exit 1",
        "Exit 2",
    ] {
        assert!(help.contains(phrase), "{phrase} missing in {help}");
    }
}

#[test]
fn weekly_hold_prevents_launch_unless_owner_allows_it() {
    let draft = Draft::new();
    let dir = draft.root.path();
    let settings = draft.read("settings.toml");
    for (harness, used, reason) in [
        ("codex-exec", "99", "ceiling 95%"),
        ("claude-print", "90", "ceiling 90%"),
        ("codex-exec", "null", "weekly gauge unread"),
    ] {
        let api = engine_api(harness);
        let out = draft
            .command(&api, ACCEPT)
            .env("USED", used)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        assert!(text(&out).1.contains(reason), "{:?}", text(&out));
        assert!(!dir.join("state/cm/attempts").exists());
        assert!(!dir.join("checkout").exists());
        assert_eq!(api.requests().len(), 1);
        draft.cleaned();
    }
    let at = time::OffsetDateTime::now_utc() + time::Duration::hours(1);
    let (hour, minute, second) = at.to_hms();
    let until = format!("{}T{hour:02}:{minute:02}:{second:02}Z", at.date());
    for (used, entry) in [
        (
            "99",
            "push_through = [{ account = 'codex', until = '2099-01-01T00:00:00Z' }]".to_owned(),
        ),
        (
            "null",
            format!("gauge_override = [{{ account = 'codex', used = 70, until = '{until}' }}]"),
        ),
    ] {
        fs::write(dir.join("settings.toml"), format!("{entry}\n{settings}")).unwrap();
        let api = api();
        let out = draft
            .command(&api, ACCEPT)
            .env("USED", used)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        draft.sent(&api, &draft.tip);
    }
    assert_eq!(draft.read("gauge").lines().count(), 7);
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
    let api = engine_api("claude-print");
    let out = draft.command(&api, ACCEPT).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("no Claude profile"),
        "{:?}",
        text(&out)
    );
    assert!(!dir.join("checkout").exists());
    assert!(!dir.join("gauge").exists());
    draft.cleaned();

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
        let out = draft.command(&api, FIX).env(key, value).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
        assert!(out.stdout.is_empty());
        assert!(text(&out).1.contains(why), "{:?}", text(&out));
        assert_eq!(api.requests().len(), 1);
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
    assert_eq!(api.requests().len(), 1);
}

#[test]
fn claude_thinking_totals_are_independent_of_model_contributions() {
    for (stream, total, contribution) in [
        (include_str!("run_loop/claude/two-calls.jsonl"), 0, 0),
        (include_str!("run_loop/claude/subagent.jsonl"), 526, 641),
    ] {
        let (draft, api) = (Draft::new(), engine_api("claude-print"));
        let out = draft
            .command(&api, ACCEPT)
            .env("SESSION", r#"{"session_id":"session-2"}"#)
            .env("COUNTS", stream.lines().last().unwrap())
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let rows = common::attempts(&draft.root.path().join("state"));
        assert_eq!(rows.len(), 1);
        let evidence = &rows[0]["evidence"];
        assert_eq!(evidence["usage"]["reasoning_output_tokens"], total);
        assert_eq!(
            evidence["model_usage"]["claude-haiku-5-5"]["reasoning_output_tokens"],
            contribution
        );
        let sent = draft.sent(&api, &draft.tip);
        assert_eq!(
            sent["usage"]["output_tokens"],
            evidence["usage"]["output_tokens"]
        );
        assert!(sent["usage"].get("reasoning_output_tokens").is_none());
    }
}

#[test]
fn draft_push_through_expires_while_capture_is_blocked() {
    blocked_capture("99", "push_through", "entry lapsed");
}

#[test]
fn draft_gauge_override_expires_while_capture_is_blocked() {
    blocked_capture("null", "gauge_override", "gauge_override ended");
}

fn blocked_capture(used: &str, entry: &str, reason: &str) {
    use std::io::Read;
    use time::{Duration, OffsetDateTime};

    let (draft, api) = (Draft::new(), api());
    let dir = draft.root.path();
    fs::create_dir_all(dir.join("state/cm")).unwrap();
    fs::write(dir.join("state/cm/attempts"), b"occupied").unwrap();
    let (stderr, mut reader, padding) = common::full_stderr();
    let expiry = OffsetDateTime::now_utc() + Duration::seconds(5);
    let until = common::stamp(expiry);
    let reset = common::stamp(expiry + Duration::minutes(30));
    let reading = if entry == "gauge_override" {
        "used = 70,"
    } else {
        ""
    };
    let settings = draft.read("settings.toml");
    fs::write(
        dir.join("settings.toml"),
        format!("{entry} = [{{ account = 'codex', {reading} until = '{until}' }}]\n{settings}"),
    )
    .unwrap();
    tool(
        dir,
        "codexbar",
        &format!(
            r#"
echo read >> "$OUT/gauge"
echo '[{{"usage":{{"secondary":{{"usedPercent":{used},"resetsAt":"{reset}"}}}}}}]'
"#
        ),
    );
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
    assert!(log.contains(reason), "{log}");
    assert!(!dir.join("checkout").exists());
    assert_eq!(api.requests().len(), 1);
    assert_eq!(
        draft.read("gauge").lines().count(),
        if used == "99" { 1 } else { 2 }
    );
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
fn fractional_weekly_reserve_prevents_a_draft_judge_launch() {
    let draft = Draft::new();
    let dir = draft.root.path();
    let settings = draft.read("settings.toml");
    fs::write(
        dir.join("settings.toml"),
        format!("{settings}\n[reserve]\ncodex = {{ weekly = 66.6 }}\n"),
    )
    .unwrap();
    let api = engine_api("codex-exec");
    let out = draft
        .command(&api, ACCEPT)
        .env("USED", "33.4")
        .output()
        .unwrap();
    let err = text(&out).1;
    assert_eq!(out.status.code(), Some(2), "{err}");
    assert!(
        err.contains("33.4% weekly") && err.contains("ceiling 33.4%"),
        "{err}"
    );
    assert!(!dir.join("state/cm/attempts").exists());
    assert!(!dir.join("checkout").exists());
    draft.cleaned();
}

#[test]
fn five_hour_hold_prevents_a_draft_judge_launch() {
    let draft = Draft::new();
    let dir = draft.root.path();
    let base = draft.read("settings.toml");
    for (settings, script, detail) in common::five_hour_cases() {
        let settings = settings.unwrap_or_default();
        let file = base.replace("[repositories]", &format!("{settings}\n[repositories]"));
        fs::write(dir.join("settings.toml"), file).unwrap();
        tool(dir, "codexbar", &script);
        let api = engine_api("codex-exec");
        let out = draft.command(&api, ACCEPT).output().unwrap();
        let err = text(&out).1;
        assert_eq!(out.status.code(), Some(2), "{err}");
        assert!(
            err.contains(&detail) && !err.contains("weekly gauge"),
            "{err}"
        );
        assert!(!dir.join("state/cm/attempts").exists());
        assert!(!dir.join("checkout").exists());
        assert_eq!(api.requests().len(), 1);
        draft.cleaned();
    }
}

#[test]
fn a_check_judges_on_the_second_listed_account_while_the_first_is_held() {
    let draft = Draft::new();
    let dir = draft.root.path();
    fs::create_dir(dir.join(".claude-spent")).unwrap();
    let settings = draft
        .read("settings.toml")
        .replace("profiles = ['judge']", "profiles = ['spent', 'judge']");
    fs::write(dir.join("settings.toml"), settings).unwrap();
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
            .env("SESSION", r#"{"session_id":"session-2"}"#)
            .output()
            .unwrap();
        (api, out)
    };
    let (api, out) = check("95");
    let err = text(&out).1;
    assert_eq!(out.status.code(), Some(2), "{err}");
    let said = "claude:spent is held by the weekly gauge, claude:judge is held by the weekly gauge";
    assert!(err.contains(said), "{err}");
    assert!(err.contains("claude:spent held (90% weekly"), "{err}");
    assert!(err.contains("claude:judge held (95% weekly"), "{err}");
    assert!(!dir.join("checkout").exists());
    assert_eq!(api.requests().len(), 1);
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
    assert_eq!(api.requests().len(), 1);
    draft.cleaned();
}
