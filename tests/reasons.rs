//! The reason a re-pin, a restore and a lane move send, and what `card show` prints of a
//! card's transitions and lanes.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::Path;
use std::process::Output;

use common::{StandIn, cm, cm_command, problem, repository, sh, text, token};
use serde_json::{Value, json};

const CARD: &str = "/v1/epochs/demo/cards/card-9";
const OLD: &str = "0123456789abcdef0123456789abcdef01234567";
const WHY: &str = "acceptance 2 named a file that moved";
const MISSING: &str = "Add --reason \"…\": it is what the next reader of the card's history gets, \
                       such as \"acceptance 2 named a file that moved\".";

fn view() -> Value {
    json!({
        "detail": {
            "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
            "edits": 3, "generation": 0, "notes": [],
            "role": {"kind": "work", "commits": [], "moves": 0, "pin": 1, "relies_on": [],
                "file": {"hash": "00", "reference": format!("cmrn:demo:card/card-9@{OLD}")}},
            "seat": {"band": "work", "position": 1}, "standing": {"kind": "planned"},
            "submissions": 0
        },
        "history": [], "lineage": "l-1",
        "line": {"card": "card-9", "lane": "build", "state": "planned", "stale": [], "waits_on": []}
    })
}

fn tokens() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for scope in ["read", "plan", "admin"] {
        token(dir.path(), "demo", scope, None);
    }
    dir
}

/// Answers the card's read with `seen` and every write with `written`.
fn api(seen: Value, written: (u16, String)) -> StandIn {
    StandIn::start(move |req, _| match req.method.as_str() {
        "GET" => (200, seen.to_string()),
        _ => written.clone(),
    })
}

fn receipt(kind: &str) -> (u16, String) {
    let receipt = match kind {
        "restored" => json!({"kind": kind}),
        "repinned" => json!({"kind": kind, "card": "card-9", "pin": "2"}),
        _ => json!({"kind": kind, "card": "card-9"}),
    };
    let written = json!({"repeated": false, "receipt": receipt, "opened": []});
    (200, written.to_string())
}

fn run(api: &StandIn, tokens: &Path, work: &Path, args: &[&str]) -> Output {
    cm_command()
        .current_dir(work)
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", tokens)
        .args(["--epoch", "demo"])
        .args(args)
        .output()
        .unwrap()
}

const REPIN: &[&str] = &[
    "card",
    "repin",
    "--card",
    "card-9",
    "--file",
    "card-9.md",
    "--at",
    "HEAD",
];
const RESTORE: &[&str] = &["restore", "--copy", "copy-1"];
const LANE: &[&str] = &["card", "edit", "--card", "card-9", "--lane", "review"];
const SWAP: &[&str] = &["card", "edit", "--card", "card-9", "--swap", "card-2"];

#[test]
fn a_repin_a_restore_and_a_lane_move_need_a_one_line_reason_before_any_request() {
    let tokens = tokens();
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("card-9.md", "new\n")]);
    let api = api(view(), receipt("edited"));
    for command in [REPIN, RESTORE, LANE] {
        for (extra, wanted) in [
            (&[][..], MISSING),
            (&["--reason", " "], MISSING),
            (
                &["--reason", "two\nlines"],
                "Add --reason \"…\" on one line",
            ),
        ] {
            let args = [command, extra].concat();
            let out = run(&api, tokens.path(), &work, &args);
            assert!(!out.status.success(), "{args:?}: {:?}", text(&out));
            assert!(text(&out).1.contains(wanted), "{args:?}: {:?}", text(&out));
        }
    }
    assert!(api.requests().is_empty());
}

#[test]
fn a_repin_and_a_lane_move_send_their_reason() {
    let tokens = tokens();
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("card-9.md", "new\n")]);
    let head = sh(&work, &["rev-parse", "HEAD"]);
    for (command, path, kind) in [(REPIN, "repin", "repinned"), (LANE, "edit", "edited")] {
        let api = api(view(), receipt(kind));
        let args = [command, &["--reason", WHY]].concat();
        let out = run(&api, tokens.path(), &work, &args);
        assert!(out.status.success(), "{args:?}: {:?}", text(&out));
        let writes = api.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].path, format!("{CARD}/{path}"));
        let body = writes[0].json();
        assert_eq!(body["reason"], WHY);
        match command == REPIN {
            true => {
                assert_eq!(body["from"], OLD);
                assert_eq!(body["file"]["commit"], head.as_str());
            }
            false => assert_eq!(
                body,
                json!({"change": "lane", "lane": "review", "edits": 3, "lineage": "l-1",
                    "reason": WHY})
            ),
        }
    }
}

#[test]
fn a_restore_sends_its_reason() {
    let tokens = tokens();
    let api = api(view(), receipt("restored"));
    let args = [RESTORE, &["--reason", WHY]].concat();
    let out = run(&api, tokens.path(), tokens.path(), &args);
    assert!(out.status.success(), "{:?}", text(&out));
    let writes = api.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].path, "/v1/restore");
    assert_eq!(writes[0].json(), json!({"copy": "copy-1", "reason": WHY}));
}

#[test]
fn a_swap_takes_no_reason() {
    let tokens = tokens();
    let api = api(view(), receipt("edited"));
    let args = [SWAP, &["--reason", WHY]].concat();
    let out = run(&api, tokens.path(), tokens.path(), &args);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("--reason"), "{:?}", text(&out));
    assert!(api.requests().is_empty());

    let out = run(&api, tokens.path(), tokens.path(), SWAP);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        api.writes()[0].json(),
        json!({"change": "swap", "card": "card-2", "edits": 3, "lineage": "l-1"})
    );
}

const MODEL: &[&str] = &["card", "edit", "--card", "card-9", "--model"];

#[test]
fn a_model_edit_names_the_model_or_none_with_the_admin_token() {
    let tokens = tokens();
    let admin = std::fs::read_to_string(tokens.path().join("demo/@admin.jwt")).unwrap();
    for (name, sent) in [("model-b", json!("model-b")), ("default", Value::Null)] {
        let api = api(view(), receipt("edited"));
        let args = [MODEL, &[name]].concat();
        let out = run(&api, tokens.path(), tokens.path(), &args);
        assert!(out.status.success(), "{name}: {:?}", text(&out));
        let writes = api.writes();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].path, format!("{CARD}/model"));
        assert_eq!(
            writes[0].header("authorization"),
            Some(format!("Bearer {}", admin.trim()).as_str())
        );
        // The whole body: with `default` the key is there and null, not left out.
        assert_eq!(
            writes[0].json(),
            json!({"model": sent, "edits": 3, "lineage": "l-1"})
        );
    }
}

#[test]
fn a_model_edit_goes_alone_and_prints_the_apis_refusal() {
    let tokens = tokens();
    let sentence = "the card's lane does not list the model the card would name";
    let api = api(view(), (409, problem("model_unlisted", sentence)));
    let named = [MODEL, &["model-z"]].concat();
    for extra in [
        ["--reason", WHY],
        ["--lane", "review"],
        ["--swap", "card-2"],
    ] {
        let args = [&named[..], &extra].concat();
        let out = run(&api, tokens.path(), tokens.path(), &args);
        assert!(!out.status.success(), "{args:?}: {:?}", text(&out));
        assert!(text(&out).1.contains("cannot be used with"), "{args:?}");
    }
    let out = run(&api, tokens.path(), tokens.path(), &MODEL[..4]);
    assert!(!out.status.success(), "{:?}", text(&out));
    let choices = "<--lane <LANE>|--swap <SWAP>|--model <NAME>>";
    assert!(text(&out).1.contains(choices), "{:?}", text(&out));
    assert!(api.requests().is_empty());

    let out = run(&api, tokens.path(), tokens.path(), &named);
    assert!(!out.status.success(), "{:?}", text(&out));
    let said = text(&out).1;
    let refusal = format!("refused model_unlisted: {sentence}");
    assert!(said.contains(&refusal), "{said}");
}

#[test]
fn a_move_of_a_card_that_is_not_planned_prints_the_apis_sentence() {
    let tokens = tokens();
    let sentence = "card-9 is working: ask for it back, or wait until it is submitted and judged";
    let api = api(view(), (409, problem("not_planned", sentence)));
    let args = [LANE, &["--reason", WHY]].concat();
    let out = run(&api, tokens.path(), tokens.path(), &args);
    assert!(!out.status.success(), "{:?}", text(&out));
    let said = text(&out).1;
    assert!(
        said.contains(&format!("refused not_planned: {sentence}")),
        "{said}"
    );
}

fn stood(state: &str, lane: &str, generation: u64) -> Value {
    json!({"state": state, "lane": lane, "generation": generation})
}

fn write(seq: u64, actor: &str, verb: &str, sides: [Value; 2]) -> Value {
    let [from, to] = sides;
    let mut row = json!({"seq": seq, "at": seq * 60, "actor": actor, "verb": verb, "to": to,
        "counters": [], "waits_added": [], "waits_removed": []});
    if !from.is_null() {
        row["from"] = from;
    }
    row
}

fn step(seq: u64, actor: &str, verb: &str, lane: &str) -> Value {
    json!({"seq": seq, "at": seq * 60, "actor": actor, "verb": verb, "lane": lane})
}

fn because(reason: &str) -> Value {
    json!({"reason": reason, "gates": [], "results": []})
}

fn judged(card: &str, gate: &str, verdict: &str, findings: Value) -> Value {
    json!({"results": [], "gates": [
        {"card": card, "gate": gate, "verdict": verdict, "findings": findings}
    ]})
}

fn shown(seen: Value) -> String {
    let tokens = tokens();
    let api = api(seen, receipt("edited"));
    let args = ["--epoch", "demo", "card", "show", "--card", "card-9"];
    let out = cm(&api.url, tokens.path(), &args);
    assert!(out.status.success(), "{:?}", text(&out));
    text(&out).0
}

#[test]
fn card_show_marks_an_archived_shipment_until_it_is_brought_back() {
    let mut seen = view();
    seen["line"]["state"] = json!("shipped");
    seen["detail"]["standing"] = json!({"kind":"done","submission":{"adopts":[]}});
    seen["line"]["archived"] = json!({"at":120,"actor":"planner","reason":"finished together"});
    seen["history"] = json!([{"seq":2,"at":120,"actor":"planner","verb":"archive",
        "event":{"verb":"archive","card":"card-9","count":2,"reason":"finished together"}}]);
    let archived = shown(seen.clone());
    assert!(archived.starts_with("card-9 on build: archived (shipped)\narchived by planner at 1970-01-01 00:02 UTC: finished together\n"), "{archived}");
    assert!(archived.contains("1 events in its history"));
    seen["line"].as_object_mut().unwrap().remove("archived");
    seen["history"].as_array_mut().unwrap().push(json!({
        "seq":3,"at":180,"actor":"planner","verb":"unarchive",
        "event":{"verb":"unarchive","card":"card-9","count":1,"reason":"keep visible"}
    }));
    let back = shown(seen);
    assert!(back.starts_with("card-9 on build: shipped\n"), "{back}");
    assert!(!back.contains("archived"));
    assert!(back.contains("2 events in its history"));
}

#[test]
fn card_show_prints_each_transition_of_a_card_shipped_after_a_review_round() {
    let (planned, working) = (stood("planned", "build", 0), stood("working", "build", 1));
    let submitted = stood("submitted", "build", 1);
    let again = stood("working", "build", 2);
    let resubmitted = stood("submitted", "build", 2);
    let findings = json!([
        {"row": "edges", "text": "An empty list panics.\nSee src/list.rs."},
        {"row": "new", "text": "The help names no unit."}
    ]);
    let mut home = write(
        5,
        "review",
        "verdict",
        [submitted.clone(), stood("planned", "build", 1)],
    );
    home["card"] = json!("card-9~review~1");
    home["counters"] = json!([{"counter": "rounds", "from": 0, "to": 1}]);
    home["why"] = judged("card-9~review~1", "review", "fix", findings);
    let mut ship = write(
        9,
        "ship",
        "verdict",
        [resubmitted.clone(), stood("shipped", "build", 2)],
    );
    ship["card"] = json!("card-9~ship~2");
    ship["why"] = judged("card-9~ship~2", "ship", "accept", json!([]));

    let mut seen = view();
    seen["transitions_from"] = json!(2);
    seen["transitions"] = json!([
        write(2, "plan", "create", [Value::Null, planned.clone()]),
        write(3, "build", "claim", [planned, working.clone()]),
        write(4, "build", "submit", [working, submitted]),
        home,
        write(
            6,
            "build",
            "claim",
            [stood("planned", "build", 1), again.clone()]
        ),
        write(7, "build", "submit", [again, resubmitted]),
        ship,
    ]);
    seen["lanes"] = json!([step(2, "plan", "create", "build")]);
    let out = shown(seen);
    assert_eq!(
        out,
        "card-9 on build: planned\n\
         transitions, recorded from event 2 (earlier writes are only in the history):\n\
         1970-01-01 00:02 UTC plan create: new → planned\n\
         1970-01-01 00:03 UTC build claim: planned → working\n\
         1970-01-01 00:04 UTC build submit: working → submitted\n\
         1970-01-01 00:05 UTC review verdict by card-9~review~1: submitted → planned, \
         rounds 0→1: review fix (card-9~review~1) [edges] An empty list panics. See src/list.rs. \
         [new] The help names no unit.\n\
         1970-01-01 00:06 UTC build claim: planned → working\n\
         1970-01-01 00:07 UTC build submit: working → submitted\n\
         1970-01-01 00:09 UTC ship verdict by card-9~ship~2: submitted → shipped: \
         ship accept (card-9~ship~2)\n\
         lanes:\n\
         1970-01-01 00:02 UTC plan build: create\n\
         0 events in its history\n"
    );
}

#[test]
fn card_show_matches_sessions_by_sequence_and_keeps_them_in_json_history() {
    let mut seen = view();
    seen["transitions_from"] = json!(2);
    seen["transitions"] = json!([
        write(
            2,
            "writer",
            "create",
            [Value::Null, stood("planned", "build", 0)]
        ),
        write(
            5,
            "writer",
            "claim",
            [stood("planned", "build", 0), stood("working", "build", 1)]
        )
    ]);
    seen["lanes"] = json!([step(2, "writer", "create", "build")]);
    seen["history"] = json!([
        {"seq": 5, "at": 300, "actor": "writer", "verb": "claim", "session": "t-2"},
        {"seq": 2, "at": 120, "actor": "writer", "verb": "create", "session": "c-1"},
        {"seq": 6, "at": 300, "actor": "writer", "verb": "note", "session": "t-2",
         "event": {"verb": "note", "card": "card-9", "generation": 1, "note": "working"}},
        {"seq": 7, "at": 300, "actor": "writer", "verb": "card_note", "session": "c-3",
         "event": {"verb": "card_note", "card": "card-9", "note": "ready"}}
    ]);
    let expected = "card-9 on build: planned\n\
        transitions, recorded from event 2 (earlier writes are only in the history):\n\
        1970-01-01 00:02 UTC writer (session c-1) create: new → planned\n\
        1970-01-01 00:05 UTC writer (session t-2) claim: planned → working\n\
        lanes:\n\
        1970-01-01 00:02 UTC writer (session c-1) build: create\n\
        4 events in its history\n\
        1970-01-01 00:05 UTC writer (session t-2) (claim 1): working\n\
        1970-01-01 00:05 UTC writer (session c-3) (card note): ready\n";
    assert_eq!(shown(seen.clone()), expected);
    let api = api(seen.clone(), receipt("edited"));
    let args = [
        "--epoch", "demo", "card", "show", "--card", "card-9", "--json",
    ];
    let out = cm(&api.url, tokens().path(), &args);
    assert!(out.status.success(), "{:?}", text(&out));
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["history"], seen["history"]);

    for row in seen["history"].as_array_mut().unwrap() {
        row.as_object_mut().unwrap().remove("session");
    }
    let plain = expected
        .replace(" (session c-1)", "")
        .replace(" (session t-2)", "")
        .replace(" (session c-3)", "");
    assert_eq!(shown(seen), plain);
}

#[test]
fn card_show_prints_the_lanes_of_a_card_moved_twice() {
    let mut seen = view();
    seen["transitions_from"] = json!(1);
    let mut first = step(4, "ops", "edit", "review");
    first["from"] = json!("build");
    first["why"] = because("the change is text only");
    let mut second = step(8, "ship", "verdict", "merge");
    second["from"] = json!("review");
    second["card"] = json!("card-9~ship~1");
    second["why"] = judged("card-9~ship~1", "ship", "conflict", json!([]));
    seen["lanes"] = json!([step(2, "plan", "create", "build"), first, second]);
    let mut moved = write(
        8,
        "ship",
        "verdict",
        [
            stood("submitted", "review", 1),
            stood("planned", "merge", 1),
        ],
    );
    moved["card"] = json!("card-9~ship~1");
    moved["why"] = judged("card-9~ship~1", "ship", "conflict", json!([]));
    seen["transitions"] = json!([moved]);
    let out = shown(seen);
    let lanes = out.split_once("lanes:\n").unwrap().1;
    assert_eq!(
        lanes,
        "1970-01-01 00:02 UTC plan build: create\n\
         1970-01-01 00:04 UTC ops review: the change is text only\n\
         1970-01-01 00:08 UTC ship merge: verdict by card-9~ship~1: ship conflict (card-9~ship~1)\n\
         0 events in its history\n"
    );
    assert!(
        out.contains(": submitted on review → planned on merge: ship conflict"),
        "{out}"
    );
}

#[test]
fn card_show_gives_a_bug_cards_result_a_cap_and_a_force_as_the_why() {
    let planned = stood("planned", "build", 1);
    let mut capped = write(
        3,
        "build",
        "release",
        [stood("working", "build", 1), planned.clone()],
    );
    capped["counters"] = json!([{"counter": "attempts", "from": 2, "to": 3}]);
    capped["why"] = json!({"reason": "the tests hung", "gates": [], "results": [],
        "cap": {"counter": "attempts", "cap": 3, "bug": "card-9~bug~1"}});
    let mut resumed = write(5, "triage", "submit", [planned.clone(), planned.clone()]);
    resumed["card"] = json!("card-9~bug~1");
    resumed["counters"] = json!([{"counter": "attempts", "from": 3, "to": 0}]);
    resumed["why"] = json!({"reason": "the runner was down", "gates": [],
        "results": [{"bug": "card-9~bug~1", "result": "resume"}]});
    let mut forced = write(7, "admin", "force", [planned, stood("shipped", "build", 1)]);
    forced["why"] = json!({"results": [], "gates": [{"card": "card-9~review~1", "gate": "review",
        "verdict": "accept", "findings": [], "reason": "read by hand"}]});
    let mut seen = view();
    seen["transitions_from"] = json!(3);
    seen["transitions"] = json!([capped, resumed, forced]);
    let out = shown(seen);
    for wanted in [
        "build release: working → planned, attempts 2→3: the tests hung; \
         attempts reached the cap of 3, card-9~bug~1 filed\n",
        "triage submit by card-9~bug~1: planned → planned, attempts 3→0: \
         the runner was down; card-9~bug~1 resume\n",
        "admin force: planned → shipped: review accept (card-9~review~1) read by hand\n",
    ] {
        assert!(out.contains(wanted), "wanted {wanted:?} in {out}");
    }
}

#[test]
fn card_show_says_when_nothing_is_recorded() {
    assert!(shown(view()).contains("\nno transitions recorded yet\n"));
    let mut seen = view();
    seen["transitions_from"] = json!(40);
    let out = shown(seen);
    assert!(
        out.contains(
            "\ntransitions, recorded from event 40 (earlier writes are only in the history): none\n"
        ),
        "{out}"
    );
}

#[test]
fn park_and_unpark_use_the_observed_edit_and_show_the_hold_until_lifted() {
    let dir = tokens();
    let edits = std::cell::Cell::new(3);
    let api = StandIn::start(move |req, _| {
        let n = edits.get();
        let outside = json!([{"met":false, "parked":"editor", "note":"Maintenance", "at":100}]);
        let mut card = view();
        card["detail"]["edits"] = json!(n);
        if n == 4 {
            card["line"]["outside"] = outside.clone();
        }
        let path = req.path.split('?').next().unwrap();
        if path == CARD {
            (200, card.to_string())
        } else if path == format!("{CARD}/edit") {
            let expected = match n {
                3 => json!({"change":"park","edits":3,"lineage":"l-1","note":"Maintenance"}),
                4 => json!({"change":"unpark","edits":4,"lineage":"l-1"}),
                _ => return (409, problem("stale_edit", "Read the card again")),
            };
            assert_eq!(req.json(), expected);
            edits.set(n + 1);
            receipt("edited")
        } else if path.ends_with("/queue") {
            let mut queue: Value =
                serde_json::from_str(&common::queue("build", &["card-9"])).unwrap();
            if n == 4 {
                let row = &mut queue["cards"][0];
                row["claimable"] = json!(false);
                row["hold"] = json!({"kind":"outside"});
                row["outside"] = outside;
            }
            (200, queue.to_string())
        } else if common::board_read(req) {
            let mut board: Value = serde_json::from_str(&common::empty_board()).unwrap();
            board["cards"] = json!([card["line"]]);
            (200, board.to_string())
        } else {
            (404, problem("no_path", "unexpected request"))
        }
    });
    let call = |args: &[&str]| {
        let out = cm_command()
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .args(["--epoch", "demo"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?} {:?}", text(&out));
        text(&out).0
    };
    call(&["park", "card-9", "--note", "Maintenance"]);
    let queue = &["queue", "--lane", "build"][..];
    for args in [
        &["card", "show", "--card", "card-9"][..],
        &["board"],
        queue,
        &["why", "card-9"],
    ] {
        let text = call(args);
        assert!(text.contains("parked by editor: Maintenance"), "{text}");
        assert!(!text.contains("claimable"), "{text}");
    }
    call(&["unpark", "card-9"]);
    assert_eq!(call(queue), "build: 1 cards\n1 card-9 work/1 claimable\n");
    let out = run(&api, dir.path(), dir.path(), &["unpark", "card-9"]);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("stale_edit: Read the card again"));
    assert_eq!(api.writes().len(), 3);
}

#[test]
fn parking_requires_a_note_before_any_call_and_both_commands_give_examples() {
    let dir = tokens();
    let api = api(view(), receipt("edited"));
    for args in [&["park", "card-9"][..], &["park", "card-9", "--note", "  "]] {
        let out = run(&api, dir.path(), dir.path(), args);
        assert!(!out.status.success());
        assert!(text(&out).1.contains("--note"), "{:?}", text(&out));
    }
    for (command, example) in [
        ("park", "cm park card-9 --note"),
        ("unpark", "cm unpark card-9"),
    ] {
        let out = run(&api, dir.path(), dir.path(), &[command, "--help"]);
        assert!(text(&out).0.contains(example));
    }
    assert!(api.requests().is_empty());
}
