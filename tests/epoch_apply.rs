//! `cm epoch apply` against a stand-in API: the lanes a table adds and drops, a table older
//! than main's, and the API's refusals.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Output;

use common::*;
use serde_json::{Value, json};

const APPLY: &str = "PUT /v1/epochs/demo";
const BOARD: &str = "GET /v1/epochs/demo/board";
const EXAMPLE: &str = "cm --epoch demo epoch apply epochs/demo.toml";

/// A table with these model lanes.
fn table(lanes: &[&str]) -> String {
    let mut text = "[files]\n\"template/frame\" = \"recipes/frame.md\"\n".to_owned();
    for lane in lanes {
        text.push_str(&format!(
            r#"
[[lanes]]
worker = "model"
kit = {{ harness = "codex", model = "model-a", effort = "high", recipe = {{ template = "frame", rules = [], skills = [] }} }}
limits = {{ capacity = 1, lease = 3600, attempts = 3 }}
lane = {{ name = "{lane}", asks = 2, preflight = false, after = [], adopts = false }}
"#
        ));
    }
    text
}

/// A checkout whose main holds a table with `lanes`, and tokens of these scopes.
struct Scene {
    dir: tempfile::TempDir,
    work: PathBuf,
}

impl Scene {
    fn new(lanes: &[&str], scopes: &[&str]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let text = table(lanes);
        let work = repository(
            dir.path(),
            &[
                ("epochs/demo.toml", text.as_str()),
                ("recipes/frame.md", "{{card}}\n"),
            ],
        );
        for scope in scopes {
            token(&dir.path().join("tokens"), "demo", scope, None);
        }
        Self { dir, work }
    }

    fn apply(&self, api: &StandIn) -> Output {
        cm_command()
            .current_dir(&self.work)
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", self.dir.path().join("tokens"))
            .args(EXAMPLE.split_whitespace().skip(1))
            .output()
            .unwrap()
    }
}

/// Take every recipe, but require a reason even on an identical reapply.
fn api(board: (u16, String), applied: (u16, String)) -> StandIn {
    with_studies(board, applied, None)
}

fn with_studies(
    board: (u16, String),
    applied: (u16, String),
    effort: Option<&'static str>,
) -> StandIn {
    StandIn::start(move |req, _| {
        if req.path == "/v1/studies" {
            if effort.is_none() {
                return (200, json!({"studies":[]}).to_string());
            }
            return (
                200,
                json!({"studies":[{"study":"speed","cards":[],"newest":{
                    "commit":"first","path":"speed.md","by":"writer","at":1,"text":"measure",
                    "asks":"How fast?","answered":"2024-01-02","answer":"fast","due":"2024-01-03",
                    "steers":["lane lane-a: effort","lane lane-a: seats","lane lane-a: waiting"],"rests_on":[],
                    "kept":{"steers":{"lane lane-a: effort":"low"},"rests_on":{}},
                    "current":{"steers":{"lane lane-a: effort":effort},"rests_on":{}}
                }}]})
                .to_string(),
            );
        }
        if req.path == "/v1/epochs/demo/tables" {
            if effort == Some("unknown") {
                return (503, problem("store", "history busy"));
            }
            let mut limits = json!({"capacity":1,"attempts":3,"lease":3600});
            if effort == Some("medium") {
                limits["capacity"] = json!(2);
                limits["waiting"] = json!(4);
            }
            return (200,json!({"tables":[{"number":1,"lanes":[{
                "worker":"model","limits":limits,"lane":{"name":"lane-a","asks":2,"preflight":null,"after":[],"adopts":false},
                "kit":{"harness":"codex","model":"model-a","effort":effort,
                    "recipe":{"template":"frame","rules":[],"skills":[]}}
            }]}]}).to_string());
        }
        if board_read(req) {
            return board.clone();
        }
        if req.method == "PUT" && req.path == "/v1/epochs/demo" {
            if req.json()["reason"]
                .as_str()
                .is_none_or(|s| s.trim().is_empty())
            {
                return (400, problem("blank", "give a reason for the table"));
            }
            return applied.clone();
        }
        assert!(req.path.starts_with("/v1/revisions/"), "{}", req.path);
        let body = req.json();
        let commit = body["commit"].as_str().unwrap();
        let mark = "0123456789abcdef0123456789abcdef";
        let reply = json!({"reference": format!("cmrn::template/frame@{commit}"), "hash": body["hash"], "mark": mark});
        (200, reply.to_string())
    })
}

fn board(lanes: &[&str]) -> (u16, String) {
    let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
    board["lanes"] = lanes
        .iter()
        .map(|lane| json!({"lane": lane, "paused": false}))
        .collect();
    (200, board.to_string())
}

fn applied() -> (u16, String) {
    (200, json!({"epoch": "demo", "lanes": []}).to_string())
}

fn routes(api: &StandIn) -> Vec<String> {
    api.requests()
        .iter()
        .map(|r| format!("{} {}", r.method, r.path))
        .collect()
}

fn move_main(work: &Path, change: impl FnOnce()) {
    change();
    sh(work, &["checkout", "-q", "--detach", "HEAD~1"]);
}

fn puts(api: &StandIn) -> Vec<Value> {
    api.requests()
        .iter()
        .filter(|r| r.method == "PUT" && r.path == "/v1/epochs/demo")
        .map(Request::json)
        .collect()
}

#[test]
fn the_apply_example_sends_the_subject_and_revision_that_last_changed_the_table() {
    let help = cm_command()
        .args(["epoch", "apply", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help = text(&help).0;
    assert!(
        help.contains(EXAMPLE) && help.contains("reason") && help.contains("subject"),
        "{help}"
    );

    let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
    let fresh = api((404, problem("no_such_epoch", "no epoch demo")), applied());
    let start = sh(&scene.work, &["rev-parse", "HEAD"]);
    let out = scene.apply(&fresh);
    assert!(out.status.success(), "{:?}", text(&out));
    let row = |name: &str| {
        json!({
            "worker": "model",
            "kit": {"harness": "codex", "model": "model-a", "effort": "high",
                    "recipe": {"template": "frame", "rules": [], "skills": []}},
            "limits": {"capacity": 1, "lease": 3600, "attempts": 3},
            "lane": {"name": name, "asks": 2, "preflight": null, "after": [], "adopts": false}
        })
    };
    assert_eq!(
        puts(&fresh),
        [json!({"lanes": [row("lane-a")], "reason": format!("start ({start})")})]
    );

    let changed = commit(
        &scene.work,
        &[("epochs/demo.toml", &table(&["lane-a", "lane-b"]))],
        "Add a second lane for checks\n\nDetails stay in Git.",
    );
    let api = api(board(&["lane-a"]), applied());
    let out = scene.apply(&api);
    assert!(out.status.success(), "{:?}", text(&out));
    let body = json!({
        "lanes": [row("lane-a"), row("lane-b")],
        "reason": format!("Add a second lane for checks ({changed})")
    });

    commit(&scene.work, &[("notes.md", "notes\n")], "Update the notes");
    let out = scene.apply(&api);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(puts(&api), [body.clone(), body]);
}

#[test]
fn a_table_commit_without_a_subject_sends_its_revision_as_the_reason() {
    let scene = Scene::new(&["lane-a"], &["plan", "admin"]);
    std::fs::write(scene.work.join("epochs/demo.toml"), table(&["lane-b"])).unwrap();
    sh(
        &scene.work,
        &["commit", "-qa", "--allow-empty-message", "-m", ""],
    );
    sh(&scene.work, &["push", "-q", "origin", "HEAD:main"]);
    let changed = sh(&scene.work, &["rev-parse", "HEAD"]);
    commit(&scene.work, &[("notes.md", "notes\n")], "Update the notes");
    let api = api(board(&["lane-a"]), applied());
    let out = scene.apply(&api);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(puts(&api)[0]["reason"], changed);
}

#[test]
fn an_apply_prints_each_lane_it_adds_and_drops_then_sends_the_table() {
    let scene = Scene::new(&["lane-a", "lane-c"], &["plan", "admin", "read"]);
    // The API compares names without regard to case, so `Lane-A` is kept.
    let api = api(board(&["Lane-A", "lane-b"]), applied());
    let out = scene.apply(&api);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).1,
        "cm: the table adds lane lane-c\ncm: the table drops lane lane-b\n"
    );
    let routes = routes(&api);
    assert_eq!(
        routes[routes.len() - 3..],
        [BOARD, "GET /v1/studies", APPLY]
    );
}

#[test]
fn an_apply_that_changes_no_lane_prints_none() {
    let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
    let api = api(board(&["lane-a"]), applied());
    let out = scene.apply(&api);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(text(&out).1, "");
    let routes = routes(&api);
    assert_eq!(
        routes[routes.len() - 3..],
        [BOARD, "GET /v1/studies", APPLY]
    );
}

#[test]
fn a_table_older_than_mains_sends_nothing_and_says_to_pull() {
    let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
    let newer = table(&["lane-a", "lane-new"]);
    move_main(&scene.work, || {
        commit(&scene.work, &[("epochs/demo.toml", &newer)], "a lane");
    });
    let api = api(board(&["lane-a", "lane-new"]), applied());
    let out = scene.apply(&api);
    let said = text(&out).1;
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("is not the table origin/main holds now")
            && said.contains("pull origin/main, then apply again"),
        "{said}"
    );
    assert_eq!(routes(&api), [""; 0]);

    // Once pulled, the same command applies.
    sh(&scene.work, &["checkout", "-q", "main"]);
    let out = scene.apply(&api);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(routes(&api).last().unwrap(), APPLY);
}

#[test]
fn a_table_main_no_longer_has_sends_nothing_and_says_to_pull() {
    let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
    move_main(&scene.work, || {
        sh(&scene.work, &["rm", "-q", "epochs/demo.toml"]);
        commit(&scene.work, &[], "the table goes");
    });
    let api = api(board(&["lane-a"]), applied());
    let out = scene.apply(&api);
    let said = text(&out).1;
    assert!(!out.status.success(), "{said}");
    assert!(
        said.contains("holds no file epochs/demo.toml")
            && said.contains("pull origin/main, then apply again"),
        "{said}"
    );
    assert_eq!(routes(&api), [""; 0]);
}

#[test]
fn an_apply_with_only_plan_and_admin_tokens_says_it_cant_compare_and_applies() {
    let scene = Scene::new(&["lane-a"], &["plan", "admin"]);
    let api = api(board(&[]), applied());
    let out = scene.apply(&api);
    let said = text(&out).1;
    assert!(out.status.success(), "{said}");
    assert!(said.contains("can't compare the table"), "{said}");
    assert!(said.contains("read.jwt"), "{said}");
    let routes = routes(&api);
    assert!(!routes.contains(&BOARD.to_owned()), "{routes:?}");
    assert_eq!(routes.last().unwrap(), APPLY);
}

#[test]
fn an_apply_whose_lanes_cant_be_read_says_so_and_applies() {
    let refusals = [
        (401, problem("token_expired", "the token has expired")),
        (503, problem("store", "the store is busy")),
    ];
    for refusal in refusals {
        let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
        let api = api(refusal.clone(), applied());
        let out = scene.apply(&api);
        let said = text(&out).1;
        assert!(out.status.success(), "{said}");
        assert!(said.contains("can't compare the table"), "{said}");
        let sentence: Value = serde_json::from_str(&refusal.1).unwrap();
        assert!(said.contains(sentence["sentence"].as_str().unwrap()));
        assert_eq!(routes(&api).last().unwrap(), APPLY);
    }
}

#[test]
fn an_apply_that_starts_an_epoch_has_nothing_to_compare() {
    let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
    let unknown = (404, problem("no_such_epoch", "no epoch demo"));
    let api = api(unknown, applied());
    let out = scene.apply(&api);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(text(&out).1, "");
    let routes = routes(&api);
    assert_eq!(routes[routes.len() - 2..], [BOARD, APPLY]);
}

#[test]
fn a_refused_apply_prints_the_apis_sentence_without_retrying() {
    let refusals = [
        (400, "blank", "give a reason for the table"),
        (
            409,
            "lane_holds_cards",
            "lane-b still holds card-7: move it with cm card edit --lane",
        ),
        (
            409,
            "lane_was_dropped",
            "lane-a was dropped from this epoch: give the lane a new name",
        ),
    ];
    for (status, code, sentence) in refusals {
        let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
        let api = api(board(&["lane-b"]), (status, problem(code, sentence)));
        let out = scene.apply(&api);
        let said = text(&out).1;
        assert!(!out.status.success(), "{said}");
        assert!(said.contains(&format!("{code}: {sentence}")), "{said}");
        assert_eq!(puts(&api).len(), 1);
    }
}

#[test]
fn study_warnings_compare_the_two_tables_and_never_stop_apply() {
    let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
    for (effort, expected) in [
        (
            "medium",
            "the table changes lane lane-a: effort for study speed",
        ),
        ("high", ""),
        ("unknown", "history busy"),
    ] {
        let api = with_studies(board(&["lane-a"]), applied(), Some(effort));
        let out = scene.apply(&api);
        let said = text(&out).1;
        assert!(out.status.success(), "{said}");
        assert_eq!(puts(&api).len(), 1);
        if expected.is_empty() {
            assert_eq!(said, "");
        } else {
            assert!(said.contains(expected), "{said}");
        }
    }
}

#[test]
fn study_seats_and_unlimited_waiting_compare_effective_limits() {
    let scene = Scene::new(&["lane-a"], &["plan", "admin", "read"]);
    for effort in ["medium", "high"] {
        let api = with_studies(board(&["lane-a"]), applied(), Some(effort));
        let out = scene.apply(&api);
        let said = text(&out).1;
        assert!(out.status.success(), "{said}");
        assert_eq!(puts(&api).len(), 1);
        if effort == "high" {
            assert_eq!(said, "");
        } else {
            for field in ["seats", "waiting"] {
                assert!(
                    said.contains(&format!(
                        "the table changes lane lane-a: {field} for study speed"
                    )),
                    "{said}"
                );
            }
        }
    }
}
