//! Moves against the stand-in, with a real main and a bare origin.
#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Output;

use common::*;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ONE: &str = "+++\nname = 'cmrn:rain:card/one'\ntitle = 'First'\nlane = \"green\" # routing\nrepo = 'demo/tools'\n+++\nlane = \"green\"\nOriginal\n";
const TWO: &str = "+++\nrelies_on = [\n 'cmrn:rain:card/one', 'cmrn:rain:card/done',\n] # waits\nname = 'cmrn:rain:card/two'\ntitle = 'Second'\nrepo = 'demo/tools'\n+++\nBody\n+++\nname = 'untouched'";
const MACHINE: &str = "+++\nname = 'cmrn:rain:card/two'\nrelies_on = []\ntitle = 'Second'\nrepo = 'demo/tools'\nlane = 'green'\n+++\nBody";
const BOTH: &[&str] = &["--to", "sun", "one", "two"];

fn hash(text: &str) -> String {
    Sha256::digest(text)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn pin(id: &str, at: &str, text: &str) -> Value {
    json!({"reference":format!("cmrn:rain:card/{id}@{at}"), "hash":hash(text)})
}

fn view(id: &str, file: Value, waits: &[&str]) -> Value {
    let waits: Vec<_> = waits
        .iter()
        .map(|w| json!({"card":w,"lane":"blue"}))
        .collect();
    json!({"lineage":"v1","history":[],
        "line":{"card":id,"state":"planned","lane":"blue","waits_on":waits,"stale":[]},
        "detail":{"edits":0,"generation":1,"submissions":0,"notes":[],
        "counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
        "seat":{"band":"work","position":1},"standing":{"kind":"planned"},
        "role":{"kind":"work","file":file,"pin":1,"moves":0,"commits":[],"relies_on":[]}}})
}

#[derive(Default)]
struct Scene {
    views: Vec<Value>,
    extra: Vec<Value>,
    entries: Vec<Value>,
    archived: Vec<u64>,
    refusal: Option<(&'static str, &'static str)>,
}

impl Scene {
    fn serve(self) -> StandIn {
        let mut source: Value = serde_json::from_str(&empty_board()).unwrap();
        source["cards"] = Value::Array(
            self.views
                .iter()
                .map(|v| v["line"].clone())
                .chain(self.extra)
                .collect(),
        );
        let mut target: Value = serde_json::from_str(&empty_board()).unwrap();
        target["lanes"] = json!([{"lane":"blue","paused":false},{"lane":"red","paused":false}]);
        StandIn::start(move |req, _| {
            let path = req.path.split('?').next().unwrap();
            let answer = match path {
                "/health" => {
                    json!({"version":"1.0.0","min_client":"0.20.0","schema":1,"open":["rain","sun"]})
                }
                "/v1/epochs/rain/board" => source.clone(),
                "/v1/epochs/sun/board" => target.clone(),
                "/v1/limbo" => {
                    let entries: Vec<_> = self
                        .entries
                        .iter()
                        .filter(|entry| {
                            req.path == "/v1/limbo?archived=true"
                                || !self.archived.contains(&entry["seq"].as_u64().unwrap())
                        })
                        .collect();
                    json!({"entries":entries})
                }
                "/v1/moves" => {
                    if let Some((code, words)) = self.refusal {
                        return (409, problem(code, words));
                    }
                    json!({"cards":["cmrn:sun:card/one","cmrn:sun:card/two"]})
                }
                _ => {
                    let Some(card) = self.views.iter().find(|v| {
                        path == format!(
                            "/v1/epochs/rain/cards/{}",
                            v["line"]["card"].as_str().unwrap()
                        )
                    }) else {
                        return (404, problem("no_such_card", "unknown card"));
                    };
                    card.clone()
                }
            };
            (200, answer.to_string())
        })
    }
}

struct Rig {
    dir: tempfile::TempDir,
    work: PathBuf,
    first: String,
    second: String,
}

impl Rig {
    fn new(two: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), &[("cards/rain/one.md", ONE)]);
        let first = sh(&work, &["rev-parse", "HEAD"]);
        let second = commit(
            &work,
            &[
                ("cards/rain/two.md", two),
                ("cards/rain/one.md", "unpinned"),
            ],
            "next",
        );
        for scope in ["read", "plan"] {
            token(dir.path(), "rain", scope, None);
        }
        Self {
            dir,
            work,
            first,
            second,
        }
    }

    fn scene(&self, two: &str) -> Scene {
        let one = view("one", pin("one", &self.first, ONE), &[]);
        let mut second = view("two", pin("two", &self.second, two), &["ONE"]);
        if two == TWO {
            second["detail"]["role"]["relies_on"] = json!([one["detail"]["role"]["file"]]);
        }
        Scene {
            views: vec![one, second],
            ..Default::default()
        }
    }

    fn origin(&self) -> String {
        sh(&self.dir.path().join("origin.git"), &["rev-parse", "main"])
    }

    fn file(&self, tip: &str, id: &str, expected: &str) -> Value {
        let path = format!("cards/sun/{id}.md");
        assert_eq!(
            sh(&self.work, &["show", &format!("{tip}:{path}")]),
            expected.trim_end()
        );
        assert_eq!(fs::read_to_string(self.work.join(&path)).unwrap(), expected);
        json!({"path":path,"text":expected,"commit":tip,"hash":hash(expected)})
    }

    fn run(&self, api: &StandIn, args: &[&str]) -> Output {
        cm_command()
            .current_dir(&self.work)
            .env_remove("CM_CARDS_DIR")
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", self.dir.path())
            .args(["--epoch", "rain", "card", "move", "--reason", "make room"])
            .args(args)
            .output()
            .unwrap()
    }

    fn refused(&self, api: &StandIn, args: &[&str], why: &str) {
        let before = self.origin();
        let out = self.run(api, args);
        assert!(
            !out.status.success() && text(&out).1.contains(why),
            "{:?}",
            text(&out)
        );
        assert!(api.writes().is_empty());
        assert_eq!(self.origin(), before);
        assert_eq!(sh(&self.work, &["rev-parse", "HEAD"]), before);
    }
}

fn sent(api: &StandIn) -> Value {
    let writes = api.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].method, "POST");
    assert_eq!(writes[0].path, "/v1/moves");
    writes[0].json()
}

#[test]
fn one_commit_and_request_use_both_pins_and_only_live_edges() {
    let rig = Rig::new(TWO);
    let mut scene = rig.scene(TWO);
    scene.views[0]["line"]["lane"] = json!("green");
    scene.views[1]["line"]["waits_on"] = json!([{"card":"one","lane":"green"},{"card":"two~pre~1","lane":"check"},{"card":"flag","lane":"triage"}]);
    scene.extra = vec![
        json!({"card":"two~pre~1","lane":"check","subject":"two","state":"planned","stale":[],"waits_on":[]}),
        json!({"card":"flag","lane":"triage","subject_lane":"blue","state":"planned","stale":[],"waits_on":[{"card":"two","lane":"blue"}]}),
    ];
    let api = scene.serve();
    fs::write(rig.work.join("unrelated"), "staged").unwrap();
    sh(&rig.work, &["add", "unrelated"]);
    fs::write(rig.work.join("cards/rain/one.md"), "local").unwrap();
    let out = rig.run(&api, &["--lane", "green=red", "--to", "sun", "one", "two"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let tip = rig.origin();
    assert!(
        sh(&rig.work, &["log", "-1", "--format=%B", &tip]).ends_with("Cm-Registration: explicit")
    );
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), tip);
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD^"]), rig.second);
    assert_eq!(
        sh(&rig.work, &["diff", "--name-only", "HEAD^", "HEAD"]),
        "cards/sun/one.md\ncards/sun/two.md"
    );
    assert_eq!(
        sh(&rig.work, &["diff", "--cached", "--name-only"]),
        "unrelated"
    );
    assert_eq!(
        fs::read_to_string(rig.work.join("cards/rain/one.md")).unwrap(),
        "local"
    );
    assert_eq!(
        text(&out).0,
        format!(
            "cmrn:rain:card/one -> cmrn:sun:card/one\ncmrn:rain:card/two -> cmrn:sun:card/two\ncommit {tip}\n"
        )
    );
    let body = sent(&api);
    assert_eq!(body["cards"][0]["lane"], "red");
    let one = rig.file(
        &tip,
        "one",
        "+++\nrelies_on = []\nname = \"cmrn:sun:card/one\"\ntitle = 'First'\nlane = \"red\" # routing\nrepo = 'demo/tools'\n+++\nlane = \"green\"\nOriginal\n",
    );
    let two = rig.file(
        &tip,
        "two",
        "+++\nrelies_on = [\"cmrn:sun:card/one\"] # waits\nname = \"cmrn:sun:card/two\"\ntitle = 'Second'\nrepo = 'demo/tools'\n+++\nBody\n+++\nname = 'untouched'",
    );
    assert_eq!(
        body,
        json!({"from":"rain","to":"sun","reason":"make room","cards":[
            {"id":"one","file":one,"lane":"red","source":rig.first},
            {"id":"two","file":two,"lane":"blue","source":rig.second}
        ]})
    );
}

#[test]
fn machine_waits_must_move_both_ways_and_become_file_edges() {
    let rig = Rig::new(MACHINE);
    let api = rig.scene(MACHINE).serve();
    rig.refused(&api, &["--to", "sun", "two"], "cmrn:rain:card/one");
    rig.refused(&api, &["--to", "sun", "one"], "cmrn:rain:card/two");
    rig.refused(&api, &["--to", "limbo", "one"], "cmrn:rain:card/two");
    assert!(!rig.work.join("cards/sun").exists());
    let out = rig.run(&api, BOTH);
    assert!(out.status.success(), "{:?}", text(&out));
    let body = sent(&api);
    // The pinned header still says green, but the live card is now blue.
    assert_eq!(body["cards"][1]["lane"], "blue");
    assert_eq!(
        body["cards"][1]["file"],
        rig.file(&rig.origin(), "two", &moved_machine("blue"))
    );
}

fn moved_machine(lane: &str) -> String {
    format!(
        "+++\nname = \"cmrn:sun:card/two\"\nrelies_on = [\"cmrn:sun:card/one\"]\ntitle = 'Second'\nrepo = 'demo/tools'\nlane = \"{lane}\"\n+++\nBody"
    )
}

#[test]
fn stale_retry_replaces_only_the_previous_output_and_sends_the_new_pin() {
    let rig = Rig::new(TWO);
    let mut scene = rig.scene(TWO);
    scene.refusal = Some(("move_stale", "one was re-pinned"));
    let api = scene.serve();
    let out = rig.run(&api, BOTH);
    let first = rig.origin();
    assert!(!out.status.success());
    let error = text(&out).1;
    assert!(
        error.contains("move_stale: one was re-pinned") && error.contains(&first),
        "{error}"
    );
    assert_eq!(sent(&api)["cards"][0]["source"], rig.first);
    let newer = ONE.replace("Original", "New text");
    let at = commit(&rig.work, &[("cards/rain/one.md", &newer)], "new revision");
    let mut scene = rig.scene(TWO);
    scene.views[0]["detail"]["role"]["file"] = pin("one", &at, &newer);
    let api = scene.serve();
    let path = rig.work.join("cards/sun/one.md");
    let previous = fs::read(&path).unwrap();
    fs::write(&path, "local edit").unwrap();
    rig.refused(&api, BOTH, "local changes");
    assert_eq!(fs::read_to_string(&path).unwrap(), "local edit");
    fs::write(&path, previous).unwrap();
    let out = rig.run(&api, BOTH);
    assert!(out.status.success(), "{:?}", text(&out));
    let tip = rig.origin();
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD^"]), at);
    assert_eq!(sent(&api)["cards"][0]["source"], at);
    assert_eq!(sent(&api)["cards"][0]["file"]["commit"], tip);
    assert!(fs::read_to_string(path).unwrap().ends_with("New text\n"));
}

#[test]
fn missing_lanes_closed_epochs_and_busy_cards_stop_before_publication() {
    let rig = Rig::new(TWO);
    let api = rig.scene(TWO).serve();
    rig.refused(
        &api,
        &["--lane", "blue=missing", "--to", "sun", "one", "two"],
        "no lane missing",
    );
    rig.refused(&api, &["--to", "snow", "one", "two"], "snow is not open");
    for state in ["submitted", "working"] {
        let mut scene = rig.scene(TWO);
        scene.views[0]["line"]["state"] = json!(state);
        rig.refused(&scene.serve(), BOTH, state);
    }
    assert!(!rig.work.join("cards/sun").exists());
}

#[test]
fn parking_uses_admin_after_submission_and_sends_only_ids() {
    let rig = Rig::new(TWO);
    let mut scene = rig.scene(TWO);
    scene.views[1]["detail"]["submissions"] = json!(1);
    let api = scene.serve();
    let args = &["--to", "limbo", "one", "two"];
    rig.refused(&api, args, "admin");
    token(rig.dir.path(), "rain", "admin", None);
    let out = rig.run(&api, args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("cmrn:rain:card/two -> limbo"));
    assert_eq!(
        sent(&api),
        json!({"from":"rain","to":"limbo","reason":"make room","cards":[{"id":"one"},{"id":"two"}]})
    );
    assert_eq!(rig.origin(), rig.second);
    assert_eq!(sh(&rig.work, &["status", "--porcelain"]), "");
    assert!(!rig.work.join("cards/limbo").exists());
}

fn mark() -> Value {
    json!({"actor":"planner","at":32,"reason":"ready","to":"cmrn:sun:card/three"})
}

fn arrivals(rig: &Rig) -> Vec<Value> {
    vec![
        json!({"seq":1,"actor":"planner","at":10,"reason":"later","lane":"green",
            "file":pin("two",&rig.second,MACHINE),"path":"cards/rain/two.md","waits_on":["cmrn:rain:card/one"]}),
        json!({"seq":2,"actor":"planner","at":11,"reason":"next time","lane":"blue",
            "file":pin("one",&rig.first,ONE),"path":"cards/rain/one.md","waits_on":[]}),
        json!({"seq":3,"actor":"planner","at":12,"reason":"on hold","lane":"blue",
            "file":pin("three",&rig.first,ONE),"path":"other.md","waits_on":["cmrn:rain:card/one"],"moved":mark()}),
    ]
}

#[test]
fn limbo_includes_archived_arrivals_on_request_and_restores_the_whole_parked_pair() {
    let rig = Rig::new(MACHINE);
    let mut entries = arrivals(&rig);
    let custom = commit(&rig.work, &[("archive/old.md", ONE)], "archive");
    entries[1]["path"] = json!("archive/old.md");
    entries[1]["file"] = pin("one", &custom, ONE);
    let api = Scene {
        entries: entries.clone(),
        archived: vec![1],
        ..Default::default()
    }
    .serve();
    let list = |extra: &[&str]| {
        let mut args = vec!["--epoch", "rain", "limbo", "list"];
        args.extend(extra);
        let out = cm(&api.url, rig.dir.path(), &args);
        assert!(out.status.success(), "{:?}", text(&out));
        text(&out).0
    };
    assert_eq!(
        list(&[]),
        "cmrn:rain:card/one blue 11 next time\ncmrn:rain:card/three blue 12 on hold\n"
    );
    assert_eq!(
        list(&["--archived"]),
        "cmrn:rain:card/two green 10 later\ncmrn:rain:card/one blue 11 next time\ncmrn:rain:card/three blue 12 on hold\n"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&list(&["--archived", "--json"])).unwrap(),
        json!({"entries":entries})
    );
    assert_eq!(api.requests()[0].path, "/v1/limbo");
    let mut args = vec![
        "--to",
        "SUN",
        "--from",
        "limbo",
        "--lane",
        "green=red",
        "cmrn:rain:card/ONE",
    ];
    rig.refused(&api, &args, "cmrn:rain:card/two");
    args[6] = "cmrn:rain:card/two";
    rig.refused(&api, &args, "cmrn:rain:card/one");
    args[6] = "cmrn:rain:card/ONE";
    args.push("cmrn:rain:card/two");
    let out = rig.run(&api, &args);
    assert!(out.status.success(), "{:?}", text(&out));
    let body = sent(&api);
    assert_eq!(body["from"], "limbo");
    assert_eq!(body["cards"][0]["id"], "cmrn:rain:card/one");
    assert_eq!(body["cards"][1]["lane"], "red");
    for card in body["cards"].as_array().unwrap() {
        assert!(card.get("source").is_none());
        assert_eq!(card["file"]["commit"], rig.origin());
    }
    assert_eq!(
        body["cards"][1]["file"],
        rig.file(&rig.origin(), "two", &moved_machine("red"))
    );
}

#[test]
fn an_archived_card_can_leave_limbo_alone() {
    let rig = Rig::new(MACHINE);
    let api = Scene {
        entries: vec![arrivals(&rig).remove(1)],
        archived: vec![2],
        ..Default::default()
    }
    .serve();
    let out = rig.run(
        &api,
        &["--from", "limbo", "--to", "sun", "cmrn:rain:card/one"],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let body = sent(&api);
    assert_eq!(body["cards"].as_array().unwrap().len(), 1);
    assert_eq!(body["cards"][0]["id"], "cmrn:rain:card/one");
}

#[test]
fn health_names_open_epochs_and_show_names_both_moves() {
    let mut card = view("two", pin("two", "0", TWO), &[]);
    card["detail"]["role"]["moved_from"] = json!({"reference":"cmrn:fog:card/two@abc","hash":"00"});
    card["line"]["state"] = json!("cancelled");
    card["line"]["archived"] = json!({"actor":"planner","at":120,"reason":"moved on"});
    card["detail"]["standing"] = json!({"kind":"cancelled","moved":mark()});
    let api = Scene {
        views: vec![card],
        ..Default::default()
    }
    .serve();
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "rain", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "rain", "card", "show", "--card", "two"],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains(
        "archived (cancelled), moved from cmrn:fog:card/two, moved to cmrn:sun:card/three"
    ));
    let out = cm(&api.url, dir.path(), &["health"]);
    assert!(
        text(&out).0.contains("open epochs: rain, sun"),
        "{:?}",
        text(&out)
    );
    assert!(api.writes().is_empty());
}

#[test]
fn move_refusals_keep_the_api_words() {
    let rig = Rig::new(TWO);
    for code in ["move_split", "move_open"] {
        let mut scene = rig.scene(TWO);
        scene.refusal = Some((code, "one is held"));
        let api = scene.serve();
        let out = rig.run(&api, &["--to", "limbo", "one", "two"]);
        assert!(!out.status.success());
        assert!(
            text(&out).1.contains(&format!("{code}: one is held")),
            "{:?}",
            text(&out)
        );
        sent(&api);
    }
}

#[test]
fn bad_pin_non_main_and_an_existing_destination_never_publish() {
    let rig = Rig::new(TWO);
    let mut bad = rig.scene(TWO);
    bad.views[1]["detail"]["role"]["file"]["hash"] = json!(hash("other bytes"));
    rig.refused(&bad.serve(), BOTH, "registered hash");
    let api = rig.scene(TWO).serve();
    sh(&rig.work, &["checkout", "-qb", "side"]);
    rig.refused(&api, BOTH, "not main");
    sh(&rig.work, &["checkout", "-q", "main"]);
    commit(
        &rig.work,
        &[("cards/sun/two.md", "another card")],
        "existing file",
    );
    rig.refused(&api, BOTH, "already holds cards/sun/two.md");
    assert!(!rig.work.join("cards/sun/one.md").exists());

    commit(
        &rig.work,
        &[("cards/sun/two.md", "from snow")],
        "Move planned cards\n\nMove cmrn:snow:card/two to cards/sun/two.md",
    );
    rig.refused(&api, BOTH, "already holds cards/sun/two.md");
    assert!(!rig.work.join("cards/sun/one.md").exists());
}

#[test]
fn a_failed_push_sends_no_move_and_leaves_local_work_alone() {
    let rig = Rig::new(TWO);
    let api = rig.scene(TWO).serve();
    executable(
        &rig.dir.path().join("origin.git/hooks/pre-receive"),
        "#!/bin/sh\necho 'refused by origin' >&2\nexit 1\n",
    );
    rig.refused(&api, BOTH, "refused by origin");
    assert!(!rig.work.join("cards/sun").exists());
}
