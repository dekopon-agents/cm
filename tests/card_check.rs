//! Check an unregistered draft against a different repository's history.
#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;

use common::{StandIn, cm_command, commit, problem, repository, sh, text, token, tool};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const DRAFT: &str = "+++\nname = 'cmrn:demo:card/topic-2'\ntitle = 'Draft'\nclasses = ['change']\nrepo = 'O/R'\n+++\nUncommitted café.\r\n";
const PACKET: &str = "Read the target.\nGive a verdict.\n";
const USAGE: &str = r#"{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4}"#;
const ACCEPT: &str = r#"{"verdict":"accept","findings":[],"blocked":null}"#;
const CHECKS: &str = "/v1/epochs/demo/checks";

fn hash(text: &str) -> String {
    Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn made() -> String {
    json!({"check":"check1","packet":PACKET,"hash":hash(PACKET),"pins":[],
        "engine":{"harness":"codex-exec","model":"test-model","effort":"high"}})
    .to_string()
}

fn api() -> StandIn {
    StandIn::start(|_, n| match n {
        0 => (200, made()),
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
        token(dir, "demo", "plan", None);
        fs::create_dir(dir.join("scratch")).unwrap();
        fs::write(
            dir.join("settings.toml"),
            format!(
                r#"
ledger = 'o/cards'
[repositories]
'o/cards' = '{0}/origin.git'
'o/r' = '{0}/target/origin.git'
[harnesses]
codex-exec = ['{0}/codex', 'exec', '--json', '--model={{model}}', 'effort={{effort}}', '-']
"#,
                dir.display()
            ),
        )
        .unwrap();
        tool(
            dir,
            "codex",
            r#"
set -eu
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
if test -n "$RESULT"; then echo "$RESULT" > .cm/result.json; fi
echo "$SESSION"
echo "$COUNTS"
exit "${STATUS:-0}"
"#,
        );
        Self { root, at, old, tip }
    }

    fn command(&self, api: &StandIn, result: &str) -> Command {
        let dir = self.root.path();
        let mut cmd = cm_command();
        cmd.current_dir(dir)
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
    let out = draft
        .command(&api, ACCEPT)
        .args(["--base", &draft.old])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(text(&out).0, "accept\ntopic: 2/5 refusals\n");
    assert_eq!(
        draft.sent(&api, &draft.old),
        json!({"verdict":"accept","findings":[],
        "session":"thread-1","usage":serde_json::from_str::<Value>(USAGE).unwrap()})
    );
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
    let (draft, api) = (Draft::new(), api());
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
    draft.cleaned();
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
    assert!(!draft.root.path().join("checkout").exists());
    draft.cleaned();
}

#[test]
fn refuses_a_changed_packet_and_does_not_repeat_a_failed_write() {
    let draft = Draft::new();
    let bad = StandIn::start(|_, _| (200, made().replace("Read the target", "Changed")));
    let out = draft.command(&bad, ACCEPT).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("sha256"), "{:?}", text(&out));
    assert!(!draft.root.path().join("checkout").exists());
    assert_eq!(bad.requests().len(), 1);
    draft.cleaned();

    let failed = StandIn::start(|_, n| match n {
        0 => (200, made()),
        _ => (503, problem("store", "try later")),
    });
    let out = draft.command(&failed, ACCEPT).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out).1.contains("try later"), "{:?}", text(&out));
    assert!(out.stdout.is_empty());
    assert_eq!(draft.sent(&failed, &draft.tip)["verdict"], "accept");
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
        "newest check",
        "bytes and lane",
        "recipe revision",
        "skips preflight",
        "check_limit",
        "Exit 0",
        "Exit 1",
        "Exit 2",
    ] {
        assert!(help.contains(phrase), "{phrase} missing in {help}");
    }
}
