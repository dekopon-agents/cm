//! `cm` against a stand-in API inside the test: no private service is needed.

mod common;

use common::*;
use serde_json::json;

#[test]
fn an_answer_with_one_extra_key_is_an_error_naming_it() {
    let api = StandIn::start(|_, _| {
        (
            200,
            r#"{"version":"0.1.0","schema":1,"min_client":"0.20.0","added":true}"#.to_owned(),
        )
    });
    let dir = tempfile::tempdir().unwrap();
    let out = cm(&api.url, dir.path(), &["health"]);
    let (_, err) = text(&out);
    assert!(!out.status.success());
    assert!(
        err.contains("get_health") && err.contains("$.added"),
        "{err}"
    );
}

#[test]
fn an_extra_key_inside_a_union_is_named_with_its_path() {
    let reply = json!({"kind": "claimed", "repeated": false, "claim": "c1", "card": "card-1",
        "generation": 1, "pins": [{"reference": "cmrn::card/card-1@0000000000000000000000000000000000000000",
        "hash": "00", "extra": 1}]});
    let api = StandIn::start(move |_, _| (200, reply.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "work", Some("lane-a"));
    let out = cm(
        &api.url,
        dir.path(),
        &[
            "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", "l1",
        ],
    );
    let (_, err) = text(&out);
    assert!(err.contains("$.pins[0].extra"), "{err}");
}

#[test]
fn every_call_says_its_version_and_never_prints_the_token() {
    let api = StandIn::start(|_, _| {
        (200, json!({"cards": [], "lanes": [], "costs": cost_lines(), "forces": 0, "preflight_rejections": 0}).to_string())
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "board", "--json"],
    );
    let (stdout, err) = text(&out);
    assert!(out.status.success(), "{err}");
    let secret = std::fs::read_to_string(dir.path().join("demo/read.jwt")).unwrap();
    assert!(!stdout.contains(secret.trim()) && !err.contains(secret.trim()));
    let seen = &api.requests()[0];
    assert_eq!(seen.header("cm-version"), Some(env!("CARGO_PKG_VERSION")));
    assert_eq!(
        seen.header("authorization"),
        Some(format!("Bearer {}", secret.trim()).as_str())
    );
    assert_eq!(seen.path, "/v1/epochs/demo/board");
    assert_eq!(stdout.lines().count(), 1);
    let board: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(board["forces"], 0);
}

fn cost_lines() -> serde_json::Value {
    let line =
        json!({"input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0, "unknown": 0});
    json!({"work": line, "gate": line, "preflight": line, "triage": line, "waste": line})
}

#[test]
fn upgrade_required_prints_the_exact_upgrade_line() {
    let refusal = json!({"code": "upgrade_required", "sentence": "this cm is older than 0.20.3: run `cm upgrade 0.20.3`", "min_client": "0.20.3"});
    let api = StandIn::start(move |_, _| (426, refusal.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(&api.url, dir.path(), &["--epoch", "demo", "board"]);
    let (_, err) = text(&out);
    assert!(!out.status.success());
    assert!(err.lines().any(|l| l == "cm upgrade 0.20.3"), "{err}");
}

#[test]
fn a_refusal_names_its_code_and_a_missing_token_names_its_file() {
    let api = StandIn::start(|_, _| (404, problem("no_such_card", "no card card-9 in demo")));
    let dir = tempfile::tempdir().unwrap();
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "card", "show", "--card", "card-9"],
    );
    assert!(text(&out).1.contains("demo/read.jwt"), "{:?}", text(&out));
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "card", "show", "--card", "card-9"],
    );
    assert!(
        text(&out).1.contains("refused no_such_card"),
        "{:?}",
        text(&out)
    );
}

#[test]
fn a_command_on_a_route_with_no_epoch_still_needs_one() {
    let api = StandIn::start(|_, _| (200, "{}".to_owned()));
    let dir = tempfile::tempdir().unwrap();
    let out = cm(&api.url, dir.path(), &["copy"]);
    assert!(text(&out).1.contains("--epoch is needed"));
    assert!(api.requests().is_empty());
}

#[test]
fn tokens_mint_into_their_folder_and_renew_only_what_ends_soon() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    let key = tokens.join("k.pem");
    let run = |args: &[&str]| cm("http://127.0.0.1:1", tokens, args);
    let out = run(&["key", "new", "--out", key.to_str().unwrap()]);
    assert_eq!(text(&out).0.trim().len(), 43);
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(
        std::fs::metadata(&key).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        !run(&["key", "new", "--out", key.to_str().unwrap()])
            .status
            .success()
    );
    let k = key.to_str().unwrap();
    assert!(
        run(&[
            "--epoch", "demo", "token", "mint", "--key", k, "--scope", "plan", "--for", "-1h"
        ])
        .status
        .success()
    );
    assert!(
        run(&[
            "--epoch", "demo", "token", "mint", "--key", k, "--scope", "read", "--for", "30d"
        ])
        .status
        .success()
    );
    assert!(
        run(&[
            "--epoch", "demo", "token", "mint", "--key", k, "--scope", "work", "--lane", "lane-a",
            "--for", "1h"
        ])
        .status
        .success()
    );
    assert!(
        !run(&[
            "--epoch", "demo", "token", "mint", "--key", k, "--scope", "work", "--for", "1h"
        ])
        .status
        .success()
    );
    assert_eq!(
        std::fs::metadata(tokens.join("demo"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    let read_before = std::fs::read_to_string(tokens.join("demo/read.jwt")).unwrap();
    let out = run(&[
        "--epoch", "demo", "--json", "token", "renew", "--key", k, "--within", "6h",
    ]);
    let renewed: serde_json::Value = serde_json::from_str(&text(&out).0).unwrap();
    let names: Vec<String> = renewed["renewed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            std::path::Path::new(p.as_str().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(names, ["lane-a.jwt", "plan.jwt"]);
    assert_eq!(
        std::fs::read_to_string(tokens.join("demo/read.jwt")).unwrap(),
        read_before
    );
    assert!(!tokens.join("demo/run.jwt").exists());
    assert!(
        run(&[
            "--epoch", "demo", "token", "mint", "--key", k, "--scope", "admin", "--for", "30m"
        ])
        .status
        .success()
    );
    let out = run(&[
        "--epoch", "demo", "token", "renew", "--key", k, "--within", "6h",
    ]);
    assert!(text(&out).1.contains("admin token"), "{:?}", text(&out));
}

const LANES: &str = r#"
[files]
"template/frame" = "recipes/frame.md"
"rule/rubric" = "recipes/rubric.toml"

[[lanes]]
worker = "model"
kit = { harness = "codex", model = "model-a", effort = "high", recipe = { template = "frame", rules = ["rubric"], skills = [] } }
limits = { capacity = 1, lease = 3600, attempts = 3 }
lane = { name = "lane-a", asks = 2, preflight = false, after = [], adopts = false }
"#;

#[test]
fn epoch_apply_registers_accepts_the_first_revision_only_and_a_rerun_adds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[
            ("epochs/demo.toml", LANES),
            ("recipes/frame.md", "{{card}}\n"),
            ("recipes/rubric.toml", "rows\n"),
        ],
    );
    let tokens = dir.path().join("tokens");
    for scope in ["plan", "admin"] {
        token(&tokens, "demo", scope, None);
    }
    let marked = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = marked.clone();
    let api = StandIn::start(move |req, _| {
        let path = req.path.as_str();
        if req.method == "PUT" && path.starts_with("/v1/revisions/") {
            let body = req.json();
            let mark = match flag.load(std::sync::atomic::Ordering::SeqCst) {
                true => json!("0123456789abcdef0123456789abcdef"),
                false => serde_json::Value::Null,
            };
            let name = path.trim_start_matches("/v1/revisions/");
            let mut reply = json!({"reference": format!("cmrn::{name}@{}", body["commit"].as_str().unwrap()), "hash": body["hash"]});
            if !mark.is_null() {
                reply["mark"] = mark;
            }
            (200, reply.to_string())
        } else if path.ends_with("/accept") {
            let body = req.json();
            (200, json!({"reference": "x", "hash": body["hash"], "mark": "0123456789abcdef0123456789abcdef"}).to_string())
        } else {
            (
                200,
                json!({"epoch": "demo", "lanes": ["lane-a"]}).to_string(),
            )
        }
    });
    let table = work.join("epochs/demo.toml");
    let apply = || {
        cm(
            &api.url,
            &tokens,
            &["--epoch", "demo", "epoch", "apply", table.to_str().unwrap()],
        )
    };
    let out = apply();
    assert!(out.status.success(), "{:?}", text(&out));
    let first = api.requests();
    let routes: Vec<String> = first
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        routes,
        [
            "PUT /v1/revisions/rule/rubric",
            "POST /v1/revisions/rule/rubric/accept",
            "PUT /v1/revisions/template/frame",
            "POST /v1/revisions/template/frame/accept",
            "PUT /v1/epochs/demo",
        ]
    );
    let accept = first[1].json();
    assert_eq!(accept.get("replaces"), None);
    let applied = first[4].json();
    assert_eq!(
        applied["lanes"][0]["lane"]["preflight"],
        serde_json::Value::Null
    );
    commit(&work, &[("notes.md", "later\n")], "an unrelated change");
    marked.store(true, std::sync::atomic::Ordering::SeqCst);
    let out = apply();
    assert!(out.status.success(), "{:?}", text(&out));
    let second: Vec<_> = api.requests().into_iter().skip(first.len()).collect();
    let routes: Vec<String> = second
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert_eq!(
        routes,
        [
            "PUT /v1/revisions/rule/rubric",
            "PUT /v1/revisions/template/frame",
            "PUT /v1/epochs/demo"
        ]
    );
    assert_eq!(
        second[0].json()["commit"],
        first[0].json()["commit"],
        "a rerun registers the same revision"
    );
}

#[test]
fn an_accept_after_a_lost_reply_resends_the_body_it_first_sent() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("recipes/frame.md", "{{card}}\n")]);
    let at = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "admin", None);
    let api = StandIn::start(|req, n| {
        match n {
        0 => (503, problem("store", "the store is busy")),
        _ => (200, json!({"reference": "cmrn::template/frame@x", "hash": req.json()["hash"], "mark": "0123456789abcdef0123456789abcdef"}).to_string()),
    }
    });
    let file = work.join("recipes/frame.md");
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "revision",
            "accept",
            "--kind",
            "template",
            "--id",
            "frame",
            "--file",
            file.to_str().unwrap(),
            "--at",
            &at,
            "--replaces",
            "fedcba9876543210fedcba9876543210",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.requests();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].body, seen[1].body);
    assert_eq!(
        seen[0].json()["replaces"],
        "fedcba9876543210fedcba9876543210"
    );
}

#[test]
fn a_file_is_registered_only_from_a_commit_on_origin_main() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("cards/card-1.md", "one\n")]);
    std::fs::write(work.join("cards/card-1.md"), "two\n").unwrap();
    sh(&work, &["commit", "-q", "-am", "unpushed"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "plan", None);
    let api = StandIn::start(|_, _| {
        (
            200,
            json!({"repeated": false, "receipt": {"kind": "created", "card": "card-1"}})
                .to_string(),
        )
    });
    let file = work.join("cards/card-1.md");
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "card",
            "create",
            "--lane",
            "lane-a",
            "--file",
            file.to_str().unwrap(),
            "--at",
            "HEAD",
        ],
    );
    assert!(
        text(&out).1.contains("not on origin/main"),
        "{:?}",
        text(&out)
    );
    assert!(api.requests().is_empty());
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "card",
            "create",
            "--lane",
            "lane-a",
            "--file",
            file.to_str().unwrap(),
            "--at",
            "HEAD~1",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0.trim(),
        "receipt.card=card-1 receipt.kind=created repeated=false"
    );
    let sent = api.requests()[0].clone();
    assert_eq!(sent.path, "/v1/epochs/demo/cards/card-1");
    assert_eq!(sent.json()["file"]["text"], "one\n");
    assert_eq!(sent.json()["file"]["path"], "cards/card-1.md");
}

#[test]
fn a_gate_claim_lays_out_its_worktree_and_a_report_for_another_launch_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(
        dir.path(),
        &[(".gitignore", "/target/\n"), ("src.txt", "a\n")],
    );
    let judged = commit(&work, &[("src.txt", "b\n")], "the change under review");
    commit(&work, &[("src.txt", "c\n")], "later");
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "work", Some("review"));
    let reply = json!({"kind": "claimed", "repeated": false, "claim": "claim-1", "card": "card-1~review~1",
        "generation": 1, "lease_until": 4_000_000_000u64, "packet": "Review the change.\n", "pins": [],
        "judges": {"kind": "commit", "commit": judged}});
    let api = StandIn::start(move |req, _| {
        match req.path.ends_with("/claims") {
        true => (200, reply.to_string()),
        false => (200, json!({"repeated": false, "receipt": {"kind": "judged", "card": "card-1~review~1", "verdict": "accept"}}).to_string()),
    }
    });
    std::fs::create_dir_all(work.join("target/debug")).unwrap();
    let w = work.to_str().unwrap();
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "review",
            "--launch",
            "launch-1",
            "--worktree",
            w,
            "--reap",
            "target",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), judged);
    assert_eq!(
        std::fs::read_to_string(work.join(".cm/packet.md")).unwrap(),
        "Review the change.\n"
    );
    let claim: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(work.join(".cm/claim.json")).unwrap())
            .unwrap();
    assert_eq!(
        (claim["claim"].as_str(), claim["kind"].as_str()),
        (Some("claim-1"), Some("gate"))
    );
    assert!(work.join(".cm/result.schema.json").exists());
    assert_eq!(sh(&work, &["status", "--porcelain"]), "");
    let sent = api.requests()[0].json();
    assert_eq!(sent["launch"], "launch-1");
    let out = cm(
        &api.url,
        &tokens,
        &[
            "verdict",
            "--worktree",
            w,
            "--launch",
            "launch-2",
            "--verdict",
            "accept",
        ],
    );
    assert!(text(&out).1.contains("stale:"), "{:?}", text(&out));
    assert_eq!(api.requests().len(), 1);
    let out = cm(
        &api.url,
        &tokens,
        &[
            "verdict",
            "--worktree",
            w,
            "--launch",
            "launch-1",
            "--verdict",
            "fix",
            "--finding",
            "row-1=the test is missing",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let posted = api.requests()[1].clone();
    assert_eq!(posted.path, "/v1/epochs/demo/claims/claim-1/result");
    assert_eq!(posted.json()["kind"], "verdict");
    assert_eq!(posted.json()["findings"][0]["row"], "row-1");
    assert!(
        !work.join("target").exists(),
        "the reap path went with the claim"
    );
}

#[test]
fn nothing_claimable_exits_zero_and_says_so() {
    let api = StandIn::start(|_, _| (409, problem("nothing_claimable", "nothing on lane-a")));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "work", Some("lane-a"));
    let out = cm(
        &api.url,
        dir.path(),
        &[
            "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", "l1",
        ],
    );
    assert!(out.status.success());
    assert!(text(&out).0.contains("nothing claimable"));
}

#[test]
fn a_hand_claim_records_its_start_under_the_work_token_first() {
    let api = StandIn::start(|req, _| match req.path.ends_with("/starts") {
        true => (
            200,
            json!({"lane": "lane-a", "launch": req.json()["launch"]}).to_string(),
        ),
        false => (409, problem("nothing_claimable", "nothing")),
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "work", Some("lane-a"));
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "claim", "--lane", "lane-a"],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.requests();
    assert_eq!(seen[0].path, "/v1/epochs/demo/lanes/lane-a/starts");
    assert_eq!(seen[1].json()["launch"], seen[0].json()["launch"]);
}
