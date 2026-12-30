//! The judge reads Git and the stand-in's pinned card views. Only its
//! final decision may leave the client as a write.
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{
    Request, StandIn, cm, cm_command, commit, problem, repository, sh, text, token, tool,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const LIST: &str = "/v1/epochs/demo/clobbers";
const WRITE: &str = "/v1/epochs/demo/clobbers/7/verdict";
const CORRECT: &str = "/v1/epochs/demo/clobbers/7/correction";
const PR: &str = "https://forge.invalid/o/r/pull/12";

fn claims(req: &Request) -> Value {
    let jwt = req
        .header("authorization")
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(jwt.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap()
}

fn sha256(text: &str) -> String {
    Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn card(name: &str, pin: &str, contents: &str) -> Value {
    json!({"detail": {"counters": {"asks":0, "attempts":1, "replaced":0, "rounds":0},
        "edits":0, "generation":1, "notes":[],
        "role":{"commits":[], "file":{"hash":sha256(contents),
            "reference": format!("cmrn:demo:card/{name}@{pin}")},
            "kind":"work", "moves":0, "pin":1, "relies_on":[]},
        "seat":{"band":"work","position":1}, "standing":{"kind":"planned"}, "submissions":1},
        "history":[], "line":{"card":name,"lane":"build","stale":[],"state":"shipped","waits_on":[]},
        "lineage":"l-1"})
}

fn verdict() -> Value {
    json!({"id":11,"actor":"judge","labelled_at":10,"verdict":"clobber","code":"wrong-shape"})
}

fn record(m: &str, c: &str) -> Value {
    json!({"epoch":"demo","id":7,"previous":[], "candidate":{
        "card":"first", "repo":"o/r", "merge_commit":m, "clobbering_commit":c,
        "who":"card","clobbering_card":"second","pr":PR,
        "card_lines":5, "moved_lines":1, "rewritten_lines":2, "extent":"some",
        "days_after_merge":2, "scanner_version":"scan-v1", "scanned_at":1234}})
}

fn listed(row: &Value) -> Value {
    let mut other = row.clone();
    other["id"] = json!(2);
    other["candidate"]["card"] = json!("unrelated");
    other["verdict"] = verdict();
    other["verdict"]["why"] = json!("another judgment");
    json!({"candidates":[other,row]})
}

struct History {
    dir: tempfile::TempDir,
    work: PathBuf,
    landed: String,
    parent: String,
    row: Value,
    first: Value,
    second: Value,
}

impl History {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cards = repository(
            &root.join("ledger"),
            &[("cards/demo/first.md", "Original request\n")],
        );
        let first = card(
            "first",
            &sh(&cards, &["rev-parse", "HEAD"]),
            "Original request\n",
        );
        let pin = commit(
            &cards,
            &[
                ("cards/demo/first.md", "Edited request"),
                ("cards/demo/second.md", "Replacement request"),
            ],
            "next",
        );
        let second = card("second", &pin, "Replacement request");
        std::fs::write(cards.join("cards/demo/second.md"), "Uncommitted request").unwrap();
        let base = (1..=24)
            .map(|i| format!("context {i}\n"))
            .collect::<String>();
        let work = repository(&root.join("code"), &[("old name", &base)]);
        let file = base
            .replace("context 5\ncontext 6", "first version\nsecond line")
            .replace("context 22", "far away");
        let landed = commit(
            &work,
            &[
                ("old name", &file),
                ("move", "move this\n"),
                ("ignored.lock", "locked\n"),
            ],
            "land",
        );
        sh(&work, &["mv", "old name", "new name"]);
        let shifted = format!("inserted\n{file}");
        let parent = commit(&work, &[("new name", &shifted)], "rename and shift");
        let changed = shifted
            .replace("first version\nsecond line", "replacement")
            .replace("context 16", "other work");
        let later = commit(
            &work,
            &[
                ("new name", &changed),
                ("move", ""),
                ("dest", "move  this\n"),
                ("ignored.lock", "new lock\n"),
            ],
            "New approach\n\nExplanation",
        );
        let row = record(&landed, &later);
        let tokens = root.join("tokens");
        token(&tokens, "demo", "read", None);
        token(&tokens, "demo", "label", None);
        forge(root, "Original body");
        Self {
            dir,
            work,
            landed,
            parent,
            row,
            first,
            second,
        }
    }

    fn api(&self, status: u16) -> StandIn {
        let (list, first, second) = (listed(&self.row), self.first.clone(), self.second.clone());
        StandIn::start(
            move |req, _| match (req.method.as_str(), req.path.as_str()) {
                ("GET", LIST) => (200, list.to_string()),
                ("GET", "/v1/epochs/demo/cards/first") => (200, first.to_string()),
                ("GET", "/v1/epochs/demo/cards/second") => (200, second.to_string()),
                ("POST", WRITE) if status == 200 => (status, verdict().to_string()),
                ("POST", WRITE) => (status, problem("verdict_exists", "already judged")),
                _ => (404, problem("no_such_candidate", "missing")),
            },
        )
    }

    fn run(&self, api: &StandIn, command: &str, args: &[&str]) -> Output {
        let root = self.dir.path();
        cm_command()
            .current_dir(&self.work)
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", root.join("tokens"))
            .env(
                "PATH",
                format!("{}:{}", root.display(), std::env::var("PATH").unwrap()),
            )
            .env("CM_CARDS_DIR", root.join("ledger/work/cards"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("CM_MODEL", "test-model")
            .env("CM_SKILL_REVISION", "revision-2")
            .args([
                "clobber",
                command,
                "--epoch",
                "demo",
                "--id",
                "7",
                "--checkout",
                "o/r=.",
            ])
            .args(args)
            .output()
            .unwrap()
    }

    fn packet(&self, api: &StandIn) -> Value {
        let out = self.run(api, "packet", &["--json"]);
        assert!(out.status.success(), "{:?}", text(&out));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn why(&self, hash: &str) -> String {
        format!(
            r#"# Preserve this text
verdict = "clobber"
code = "wrong-shape"
packet = "{hash}"
rule = "The interface changed."
confidence = "medium"
falsifier = "Old callers still work."
[candidate]
epoch = "demo"
id = 7
[[evidence]]
kind = "commit"
ref = "{}"
says = "Landed here."
[[evidence]]
kind = "path"
ref = "o/r:new name:6-7@{}"
says = "Removed here."
[[alternatives]]
verdict = "not-clobber"
kind = "refactor"
why_not = "Different behavior."
"#,
            self.landed, self.parent
        )
    }

    fn judge(&self, api: &StandIn, why: &str) -> Output {
        std::fs::write(self.work.join("why.toml"), why).unwrap();
        self.run(api, "judge", &["--why", "why.toml"])
    }
}

fn forge(dir: &Path, body: &str) {
    tool(
        dir,
        "gh",
        &format!(
            r#"[ "$*" = "pr view {PR} --json body" ] || exit 1
echo '{{"body":"{body}"}}'"#
        ),
    );
}

#[test]
fn packet_traces_only_rewritten_hunks_and_pinned_cards() {
    let h = History::new();
    let api = h.api(200);
    let out = h.run(&api, "packet", &[]);
    let (plain, err) = text(&out);
    assert!(out.status.success(), "{err}");
    let (packet, hash) = plain.rsplit_once("sha256 ").unwrap();
    assert_eq!(hash, format!("{}\n", sha256(packet)));
    assert_eq!(h.packet(&api), json!({"packet":packet,"hash":hash.trim()}));
    for part in [
        "scan-v1",
        "Original request",
        "Replacement request",
        "+first version",
        "-first version",
        " context 7",
        "+replacement",
        "New approach\n\nExplanation",
        "Original body",
        &format!("old name:5-6@{}", h.landed),
        &format!("new name:6-7@{}", h.parent),
    ] {
        assert!(packet.contains(part), "missing {part}: {packet}");
    }
    for part in [
        "another judgment",
        "unrelated",
        "Edited request",
        "Uncommitted request",
        "far away",
        "other work",
        "move this",
        "ignored.lock",
    ] {
        assert!(!packet.contains(part), "unexpected {part}: {packet}");
    }
    assert!(
        api.requests()
            .iter()
            .all(|r| r.method == "GET" && claims(r)["scopes"] == crate::common::scopes("read"))
    );
}

#[test]
fn packet_reads_the_later_card_in_the_epoch_it_shipped_in() {
    let h = History::new();
    let ledger = h.dir.path().join("ledger/work");
    let pin = commit(
        &ledger,
        &[("cards/next/second.md", "The next epoch's request")],
        "next epoch",
    );
    let (first, list) = (h.first.clone(), listed(&h.row));
    let mut shipped = card("second", &pin, "The next epoch's request");
    shipped["merge_commit"] = h.row["candidate"]["clobbering_commit"].clone();
    // The same id in the landed card's own epoch, moved on, shipped as another commit, or
    // shipped by force, which leaves no commit in cm.
    for (state, merge) in [
        ("cancelled", Value::Null),
        ("shipped", json!("1".repeat(40))),
        ("shipped", Value::Null),
    ] {
        let mut other = h.second.clone();
        other["line"]["state"] = json!(state);
        if !merge.is_null() {
            other["merge_commit"] = merge;
        }
        token(&h.dir.path().join("tokens"), "next", "read", None);
        let (list, first, shipped) = (list.clone(), first.clone(), shipped.clone());
        let api = StandIn::start(move |req, _| match req.path.as_str() {
            LIST => (200, list.to_string()),
            "/v1/epochs/demo/cards/first" => (200, first.to_string()),
            "/v1/epochs/demo/cards/second" => (200, other.to_string()),
            "/v1/epochs/next/cards/second" => (200, shipped.to_string()),
            _ => (404, problem("no_such_card", "missing")),
        });
        let value = h.packet(&api);
        let packet = value["packet"].as_str().unwrap();
        assert!(packet.contains("The next epoch's request"), "{packet}");
        assert!(!packet.contains("Replacement request"), "{packet}");
    }
}

#[test]
fn packet_leaves_out_the_paths_the_scan_ignores() {
    let h = History::new();
    let config = h.dir.path().join("config/cm");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("settings.toml"),
        "[clobber.ignore]\n\"o/r\" = [\"new name\"]\n",
    )
    .unwrap();
    let out = h.run(&h.api(200), "packet", &[]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("no rewritten lines"),
        "{:?}",
        text(&out)
    );
}

#[test]
fn packet_leaves_out_lines_the_card_only_moved() {
    let mut h = History::new();
    let base = std::fs::read_to_string(h.work.join("new name")).unwrap();
    let moved = "context 8\ncontext 9\ncontext 10\n";
    let landed = commit(
        &h.work,
        &[
            ("new name", &base.replace(moved, "")),
            ("split", &format!("{moved}fresh one\nfresh two\n")),
        ],
        "split",
    );
    let later = commit(&h.work, &[("split", "unlike\n")], "rewrite");
    h.row = record(&landed, &later);
    let value = h.packet(&h.api(200));
    let packet = value["packet"].as_str().unwrap();
    assert!(packet.contains(&format!("\nsplit:4-5@{landed}\nsplit:4-5@{landed}\n")));
}

#[test]
fn missing_commit_and_bad_lines_stop_before_any_request() {
    let h = History::new();
    let api = h.api(200);
    let bad = "0".repeat(40);
    let why = h
        .why(&"1".repeat(64))
        .replace(&h.landed, &bad)
        .replace("6-7@", "6-99@");
    let out = h.judge(&api, &why);
    let (_, err) = text(&out);
    assert!(!out.status.success());
    assert!(
        err.contains(&bad) && err.contains("6-99") && err.contains("past the file"),
        "{err}"
    );
    assert!(api.requests().is_empty());
}

#[test]
fn changed_pr_body_invalidates_the_packet_before_writing() {
    let h = History::new();
    let api = h.api(200);
    let packet = h.packet(&api);
    let hash = packet["hash"].as_str().unwrap();
    forge(h.dir.path(), "Edited body");
    let out = h.judge(&api, &h.why(hash));
    let (_, err) = text(&out);
    assert!(!out.status.success());
    assert!(err.contains(hash) && err.contains("packet read"), "{err}");
    assert!(api.requests().iter().all(|r| r.method == "GET"));
}

#[test]
fn judge_sends_one_unchanged_why_with_an_epoch_label() {
    let h = History::new();
    let api = h.api(200);
    let why = h.why(h.packet(&api)["hash"].as_str().unwrap());
    let out = h.judge(&api, &why);
    assert!(out.status.success(), "{:?}", text(&out));
    let writes: Vec<_> = api
        .requests()
        .into_iter()
        .filter(|r| r.method != "GET")
        .collect();
    assert_eq!(writes.len(), 1);
    let req = &writes[0];
    assert_eq!((&*req.method, &*req.path), ("POST", WRITE));
    let grant = claims(req);
    assert_eq!(grant["scopes"], crate::common::scopes("label"));
    assert_eq!(grant["epoch"], "demo");
    assert!(grant.get("lane").is_none());
    assert_eq!(
        req.json(),
        json!({"why":why,"model":"test-model","skill_revision":"revision-2"})
    );
    for status in [409, 503] {
        let refused = h.api(status);
        let out = h.judge(&refused, &why);
        assert!(!out.status.success());
        assert!(text(&out).1.contains("already judged"), "{:?}", text(&out));
        assert_eq!(
            refused
                .requests()
                .iter()
                .filter(|r| r.method == "POST")
                .count(),
            1
        );
    }
}

#[test]
fn correction_keeps_the_admin_reason_word_for_word() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "admin", None);
    let api = StandIn::start(|_, _| (200, verdict().to_string()));
    let reason = "  Keep this.\nThe owner's  words.  ";
    for (verdict, flag, detail) in [
        ("clobber", "--code", "over-built"),
        ("not-clobber", "--kind", "rollback"),
    ] {
        let out = cm(
            &api.url,
            dir.path(),
            &[
                "clobber",
                "correct",
                "--epoch",
                "demo",
                "--id",
                "7",
                "--verdict",
                verdict,
                flag,
                detail,
                "--reason",
                reason,
            ],
        );
        assert!(out.status.success(), "{:?}", text(&out));
        let requests = api.requests();
        let req = requests.last().unwrap();
        assert_eq!((&*req.method, &*req.path), ("POST", CORRECT));
        assert_eq!(claims(req)["scopes"], crate::common::scopes("admin"));
        assert_eq!(
            req.json(),
            json!({"verdict":verdict, (flag.trim_start_matches('-')):detail, "reason":reason})
        );
    }
    let out = cm(
        &api.url,
        dir.path(),
        &[
            "clobber",
            "correct",
            "--epoch",
            "demo",
            "--id",
            "7",
            "--verdict",
            "clobber",
            "--kind",
            "rollback",
            "--reason",
            reason,
        ],
    );
    assert!(!out.status.success());
    assert_eq!(api.requests().len(), 2);
}

#[test]
fn list_requests_the_unjudged_filter_only_when_asked() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let api = StandIn::start(|req, _| {
        let row = record(&"1".repeat(40), &"2".repeat(40));
        (
            200,
            if req.path == LIST {
                listed(&row)
            } else {
                json!({"candidates":[row]})
            }
            .to_string(),
        )
    });
    let args = ["clobber", "list", "--epoch", "demo"];
    let out = cm(&api.url, dir.path(), &args);
    assert!(
        out.status.success() && text(&out).0.contains("clobber wrong-shape"),
        "{:?}",
        text(&out)
    );
    let out = cm(
        &api.url,
        dir.path(),
        &[&args[..], &["--unjudged", "--json"]].concat(),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["candidates"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let requests = api.requests();
    assert_eq!(requests[1].path, format!("{LIST}?state=unjudged"));
    assert!(
        requests
            .iter()
            .all(|r| claims(r)["scopes"] == crate::common::scopes("read"))
    );
}

#[test]
fn session_without_a_pull_needs_only_the_landed_card_and_a_good_pin() {
    let mut h = History::new();
    h.row["candidate"]["who"] = json!("session");
    let candidate = h.row["candidate"].as_object_mut().unwrap();
    candidate.remove("pr");
    candidate.remove("clobbering_card");
    let api = h.api(200);
    let value = h.packet(&api);
    let packet = value["packet"].as_str().unwrap();
    assert!(packet.contains("Original request"));
    assert!(!packet.contains("Replacement request") && !packet.contains("Original body"));
    assert_eq!(api.requests().len(), 2);

    h.first["detail"]["role"]["file"]["hash"] = json!("0".repeat(64));
    let out = h.run(&h.api(200), "packet", &[]);
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(text(&out).1.contains("registered hash"), "{:?}", text(&out));
}

#[test]
fn wrong_candidate_and_missing_digest_are_reported_together() {
    let h = History::new();
    let api = h.api(200);
    let out = h.judge(&api, &h.why("").replace("id = 7", "id = 8"));
    let (_, err) = text(&out);
    assert!(!out.status.success());
    assert!(
        err.contains("candidate") && err.contains("SHA-256"),
        "{err}"
    );
    assert!(api.requests().is_empty());
}
