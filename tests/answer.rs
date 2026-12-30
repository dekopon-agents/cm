//! Named answers against the stand-in API, including interrupted claims and reports.

#![allow(clippy::disallowed_methods)]

mod common;

use std::cell::RefCell;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use common::{Reply, Request, StandIn, problem, text, token};
use serde_json::{Value, json};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const CARD: &str = "question";
const BUG: &str = "subject~bug~1";
const ANSWER: &[&str] = &["--summary", "Answer"];
const GET: &str = "/v1/epochs/demo/cards/";
const SUBJECT: &str = "/v1/epochs/demo/cards/subject";
const EVENTS: &str = "/v1/epochs/demo/events";
const START: &str = "/v1/epochs/demo/lanes/disputes/starts";
const CLAIM: &str = "/v1/epochs/demo/lanes/disputes/claims";
const NOTE: &str = "/v1/epochs/demo/claims/claim-1/notes";
const RESULT: &str = "/v1/epochs/demo/claims/claim-1/result";
const RELEASE: &str = "/v1/epochs/demo/claims/claim-1/release";

fn tokens() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    token(dir.path(), "demo", "work", Some("disputes"));
    dir
}

fn command(api: &StandIn, tokens: &Path) -> Command {
    let mut cmd = common::cm_command();
    cmd.env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", tokens)
        .env("CM_PATIENCE_SECONDS", "0")
        .args(["--epoch", "demo", "answer"]);
    cmd
}

fn answer(api: &StandIn, tokens: &Path, card: &str, word: &str, extra: &[&str]) -> Output {
    command(api, tokens)
        .args(["--card", card, word, "--commit", COMMIT])
        .args(extra)
        .output()
        .unwrap()
}

fn view(card: &str, kind: &str) -> Value {
    let role = match kind {
        "bug" => json!({"kind": "bug", "why": "hand"}),
        "preflight" => json!({"kind": "preflight", "pin": 1}),
        "work" => json!({
            "kind": "work", "commits": [], "moves": 0, "pin": 1, "relies_on": [],
            "file": {"hash": "00", "reference": format!("cmrn:demo:card/{card}@{COMMIT}")}
        }),
        _ => panic!("{kind}"),
    };
    let mut line =
        json!({"card": card, "lane": "disputes", "state": "planned", "stale": [], "waits_on": []});
    if kind != "work" {
        line["subject"] = json!("subject");
    }
    json!({
        "detail": {
            "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
            "edits": 0, "generation": 0, "notes": [], "role": role,
            "seat": {"band": kind, "position": 1}, "standing": {"kind": "planned"},
            "submissions": 0
        },
        "history": [], "line": line, "lineage": "l-1"
    })
}

fn working(mut view: Value, launch: &str, named: Option<&str>) -> Value {
    view["line"]["state"] = json!("working");
    view["detail"]["generation"] = json!(1);
    let mut standing = json!({"kind": "working", "claim": "claim-1", "generation": 1, "launch": launch, "cut": false});
    if let Some(named) = named {
        standing["named"] = json!(named);
    }
    view["detail"]["standing"] = standing;
    view
}

fn lane_bug() -> Value {
    let mut seen = view(BUG, "bug");
    seen["line"].as_object_mut().unwrap().remove("subject");
    seen["line"]["subject_lane"] = json!("build");
    seen
}

fn ok(body: Value) -> (u16, String) {
    (200, body.to_string())
}

fn claimed(card: &str, kind: &str) -> (u16, String) {
    ok(json!({
        "kind": "claimed", "repeated": false, "claim": "claim-1", "card": card,
        "card_kind": kind, "generation": 1, "pins": []
    }))
}

fn written(path: &str, card: &str) -> (u16, String) {
    let receipt = match path {
        NOTE => json!({"kind": "noted", "card": card}),
        RESULT => json!({"kind": "submitted", "card": card, "submission": 1}),
        RELEASE => json!({"kind": "released", "card": card}),
        _ => panic!("{path}"),
    };
    ok(json!({"repeated": false, "receipt": receipt, "opened": []}))
}

fn child(seq: u64, parent: &str, front: bool, commit: &str) -> Value {
    let card = format!("child-{seq}");
    json!({
        "seq":seq, "at":42, "actor":"t", "verb":"create", "opened":[],
        "receipt":{"kind":"created","card":card},
        "event":{"verb":"create", "lane":"build",
            "parent":{"card":parent,"generation":1,"front":front},
            "file":{"reference":format!("cmrn:demo:card/{card}@{commit}"),"hash":"00"}}
    })
}

fn events(entries: Vec<Value>) -> (u16, String) {
    ok(json!({"lineage":"l-1","page":"all","entries":entries}))
}

fn standard(req: &Request, view: &Value) -> (u16, String) {
    let card = view["line"]["card"].as_str().unwrap();
    match req.path.as_str() {
        SUBJECT => ok(self::view("subject", "work")),
        path if path.starts_with(GET) => ok(view.clone()),
        EVENTS => events(vec![child(1, BUG, true, COMMIT)]),
        START => ok(json!({"lane": "disputes", "launch": req.json()["launch"]})),
        CLAIM => claimed(card, view["detail"]["role"]["kind"].as_str().unwrap()),
        path @ (NOTE | RESULT | RELEASE) => written(path, card),
        path => panic!("unexpected request: {path}"),
    }
}

/// Check the full conversation, then return the initial card read and the writes.
fn conversation(api: &StandIn, tokens: &Path, card: &str, steps: &[&str]) -> Vec<Request> {
    let requests = api.requests();
    let paths: Vec<_> = requests.iter().map(|req| req.path.as_str()).collect();
    assert_eq!(requests.len(), steps.len() + 1, "{paths:?}");
    let read = format!("{GET}{card}");
    let expected = std::iter::once(read.as_str()).chain(steps.iter().copied());
    for (req, path) in requests.iter().zip(expected) {
        let (method, name) = if path == read || path == EVENTS || path == SUBJECT {
            ("GET", "read")
        } else {
            ("POST", "disputes")
        };
        let token = std::fs::read_to_string(tokens.join(crate::common::filename(name))).unwrap();
        assert_eq!((req.method.as_str(), req.path.as_str()), (method, path));
        assert!(
            req.header("authorization")
                .is_some_and(|v| v == format!("Bearer {}", token.trim())),
            "{method} {path} did not use the {name} token"
        );
    }
    requests
        .into_iter()
        .filter(|req| req.path != EVENTS && req.path != SUBJECT)
        .collect()
}

fn new_claim(requests: &[Request], card: &str, out: &Output) {
    let launch = requests[1].json()["launch"].as_str().unwrap().to_owned();
    assert!(!launch.is_empty());
    assert!(
        text(out).1.contains(&format!("launch {launch}")),
        "{:?}",
        text(out)
    );
    assert_eq!(requests[1].json(), json!({"launch": launch}));
    assert_eq!(requests[2].json(), json!({"launch": launch, "card": card}));
}

fn revision() -> Value {
    json!({"kind": "commit", "commit": COMMIT})
}

#[test]
fn answers_a_bug_with_either_word() {
    let tokens = tokens();
    for word in ["resume", "replace"] {
        let api = StandIn::start(|req, _| standard(req, &view(BUG, "bug")));
        use common::telemetry::{attribute, collector, named, sent_in, spans};
        let otlp = collector();
        let out = command(&api, tokens.path())
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
            .args(["--card", BUG, word, "--commit", COMMIT])
            .args(["--summary", "The file moved."])
            .output()
            .unwrap();
        let all = spans(&otlp, "/v1/traces", "claim-1");
        let report = named(&all, "cm.bug_result");
        assert_eq!(attribute(report, "cm.work_card")["stringValue"], "subject");
        assert_eq!(attribute(report, "cm.result")["stringValue"], word);
        assert_eq!(attribute(report, "cm.commit")["stringValue"], COMMIT);
        assert!(out.status.success(), "{:?}", text(&out));
        let steps = match word {
            "replace" => &[EVENTS, START, CLAIM, NOTE, SUBJECT, RESULT][..],
            _ => &[START, CLAIM, NOTE, RESULT],
        };
        let sent = conversation(&api, tokens.path(), BUG, steps);
        new_claim(&sent, BUG, &out);
        assert!(sent[0].header("traceparent").is_some());
        for (at, name) in [(1, "cm.start"), (2, "cm.claim"), (4, "cm.bug_result")] {
            sent_in(&sent[at], &all, named(&all, name));
        }
        assert_eq!(sent[3].json(), json!({"note": "The file moved."}));
        assert_eq!(
            sent[4].json(),
            json!({
                "kind": "result", "result": word, "reason": "The file moved.", "revision": revision(), "adopts": []
            })
        );
    }
}

#[test]
fn answer_refuses_a_different_replace_commit_before_starting() {
    let tokens = tokens();
    let api = StandIn::start(|req, _| standard(req, &view(BUG, "bug")));
    let out = command(&api, tokens.path())
        .args([
            "--card",
            BUG,
            "replace",
            "--commit",
            &"a".repeat(40),
            "--summary",
            "Answer",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains(COMMIT), "{:?}", text(&out));
    conversation(&api, tokens.path(), BUG, &[EVENTS]);
}

fn held_bug(entries: Vec<Value>) -> StandIn {
    let mut seen = working(view(BUG, "bug"), "launch-1", Some(BUG));
    seen["detail"]["generation"] = json!(2);
    seen["detail"]["standing"]["generation"] = json!(2);
    StandIn::start(move |req, _| {
        if common::board_read(req) {
            let mut board: Value = serde_json::from_str(&common::empty_board()).unwrap();
            board["cards"] = json!([seen["line"]]);
            return ok(board);
        }
        if req.path == CLAIM {
            return ok(
                json!({"kind":"claimed","repeated":false,"claim":"claim-1","card":BUG,
                "card_kind":"bug","generation":2,"pins":[],"packet":"bug\n"}),
            );
        }
        if req.path == EVENTS {
            return events(entries.clone());
        }
        standard(req, &seen)
    })
}

#[test]
fn bug_result_uses_the_newest_front_child_across_generations() {
    let tokens = tokens();
    let dir = tempfile::tempdir().unwrap();
    let work = common::repository(dir.path(), &[("source", "subject\n")]);
    let other = common::sh(&work, &["rev-parse", "HEAD"]);
    let old = "b".repeat(40);
    let api = held_bug(vec![
        child(1, BUG, true, &old),
        child(2, "SUBJECT~bug~1", true, COMMIT),
        child(3, BUG, false, &old),
        child(4, "other~bug~1", true, &old),
    ]);
    let tree = ["--worktree", work.to_str().unwrap(), "--launch", "launch-1"];
    let run = |args: &[&str], holder: &[&str]| {
        common::cm(
            &api.url,
            tokens.path(),
            &[&["--epoch", "demo"][..], args, holder].concat(),
        )
    };
    let out = run(&["claim", "--lane", "disputes", "--card", BUG], &tree);
    assert!(out.status.success(), "{:?}", text(&out));
    common::sh(&work, &["remote", "remove", "origin"]);
    for holder in [tree, ["--lane", "disputes", "--claim", "claim-1"]] {
        let before = api.writes().len();
        let out = run(
            &[
                "bug-result",
                "replace",
                "--reason",
                "It split.",
                "--commit",
                &other,
            ],
            &holder,
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(text(&out).1.contains(COMMIT), "{:?}", text(&out));
        assert_eq!(api.writes().len(), before);
        let out = run(&["bug-result", "replace", "--reason", "It split."], &holder);
        assert!(out.status.success(), "{:?}", text(&out));
        let writes = api.writes();
        assert_eq!(writes.len(), before + 1);
        assert_eq!(writes[before].path, RESULT);
        assert_eq!(writes[before].json()["revision"], revision());
        assert_eq!(writes[before].json()["reason"], "It split.");
    }
}

#[test]
fn replace_requires_a_front_child_with_a_commit_before_any_write() {
    let tokens = tokens();
    for (entries, reason) in [
        (vec![child(1, BUG, false, COMMIT)], "cm child --front"),
        (
            vec![child(1, BUG, true, COMMIT), child(2, BUG, true, "bad")],
            "bad",
        ),
    ] {
        let held = held_bug(entries.clone());
        let out = common::cm(
            &held.url,
            tokens.path(),
            &[
                "--epoch",
                "demo",
                "bug-result",
                "replace",
                "--reason",
                "It split.",
                "--lane",
                "disputes",
                "--claim",
                "claim-1",
            ],
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(text(&out).1.contains(reason), "{:?}", text(&out));
        assert!(held.writes().is_empty());

        let api = StandIn::start(move |req, _| match req.path.as_str() {
            EVENTS => events(entries.clone()),
            _ => standard(req, &view(BUG, "bug")),
        });
        let out = answer(
            &api,
            tokens.path(),
            BUG,
            "replace",
            &["--summary", "It split."],
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(text(&out).1.contains(reason), "{:?}", text(&out));
        conversation(&api, tokens.path(), BUG, &[EVENTS]);
    }
}

#[test]
fn ships_a_question_after_keeping_its_summary() {
    let tokens = tokens();
    let api = StandIn::start(|req, _| standard(req, &view(CARD, "work")));
    let out = answer(
        &api,
        tokens.path(),
        CARD,
        "ship",
        &["--summary", "Use the first option.", "--json"],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let receipt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(receipt["receipt"]["kind"], "submitted");
    let sent = conversation(&api, tokens.path(), CARD, &[START, CLAIM, NOTE, RESULT]);
    new_claim(&sent, CARD, &out);
    assert_eq!(sent[3].json(), json!({"note": "Use the first option."}));
    assert_eq!(
        sent[4].json(),
        json!({"kind": "submission", "revision": revision(), "adopts": []})
    );
}

#[test]
fn answers_a_later_card_without_editing_the_belt() {
    let tokens = tokens();
    let mut view = view(BUG, "bug");
    view["detail"]["seat"]["position"] = json!(3);
    let api = StandIn::start(move |req, _| standard(req, &view));
    let out = answer(
        &api,
        tokens.path(),
        BUG,
        "resume",
        &["--summary", "Already fixed."],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = conversation(&api, tokens.path(), BUG, &[START, CLAIM, NOTE, RESULT]);
    new_claim(&sent, BUG, &out);
    assert_eq!(sent[3].json(), json!({"note": "Already fixed."}));
    assert_eq!(sent[4].json()["result"], "resume");
}

#[test]
fn preflight_refusals_only_read_the_card() {
    let tokens = tokens();
    let bug = view(BUG, "bug");
    let question = view(CARD, "work");
    let mut other_lane = question.clone();
    other_lane["line"]["lane"] = json!("build");
    let mut old_lane = question.clone();
    old_lane["line"]["lane"] = json!("owner");
    let mut shipped = question.clone();
    shipped["line"]["state"] = json!("shipped");
    shipped["detail"]["standing"] = json!({"kind": "done", "submission": {"adopts": []}});
    let gate = view(CARD, "preflight");
    let lane_bug = lane_bug();
    let mut missing_subject = bug.clone();
    missing_subject["line"]
        .as_object_mut()
        .unwrap()
        .remove("subject");
    for (view, word, extra, wanted) in [
        (&bug, "ship", &[][..], "resume or replace"),
        (&question, "resume", &[], "ship"),
        (&question, "replace", &[], "ship"),
        (
            &lane_bug,
            "resume",
            &[],
            "cm --epoch demo claim --lane disputes --card subject~bug~1",
        ),
        (
            &lane_bug,
            "replace",
            &[],
            "cm --epoch demo bug-result --lane disputes --claim <claim-id> --commit 0123456789abcdef0123456789abcdef01234567",
        ),
        (&gate, "resume", &[], "verdict"),
        (
            &missing_subject,
            "resume",
            &[],
            "neither subject nor subject_lane",
        ),
        (
            &other_lane,
            "ship",
            &["--summary", "Answer"],
            "build: planned. cm answer requires the disputes lane",
        ),
        (
            &old_lane,
            "ship",
            &["--summary", "Answer"],
            "cm answer requires the disputes lane",
        ),
        (
            &shipped,
            "ship",
            &["--summary", "Answer"],
            "disputes: shipped",
        ),
        (&question, "ship", &[], "requires --summary"),
        (
            &question,
            "ship",
            &["--summary", "   "],
            "requires --summary",
        ),
        (
            &working(question.clone(), "launch-1", None),
            "ship",
            &["--summary", "Answer"],
            "disputes: working",
        ),
        (
            &working(question.clone(), "launch-1", None),
            "ship",
            &["--summary", "Answer", "--launch", "launch-2"],
            "disputes: working",
        ),
    ] {
        let card = view["line"]["card"].as_str().unwrap().to_owned();
        let view = view.clone();
        let api = StandIn::start(move |req, _| standard(req, &view));
        let out = answer(&api, tokens.path(), &card, word, extra);
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(
            text(&out).1.contains(wanted),
            "wanted {wanted:?} in {:?}",
            text(&out)
        );
        conversation(&api, tokens.path(), &card, &[]);
    }
}

#[test]
fn held_lane_bug_gives_a_claim_command_that_recovers_its_id() {
    let tokens = tokens();
    for named in [Some(BUG), Some("other"), None] {
        let seen = working(lane_bug(), "launch-1", named);
        let api = StandIn::start(move |req, _| standard(req, &seen));
        let out = answer(
            &api,
            tokens.path(),
            BUG,
            "resume",
            &["--launch", "launch-1"],
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        conversation(&api, tokens.path(), BUG, &[]);
        let stderr = text(&out).1;
        let claim = stderr.lines().find(|line| line.starts_with("cm ")).unwrap();
        let mut expected = "cm --epoch demo claim --lane disputes --launch launch-1".to_owned();
        if let Some(card) = named {
            expected.push_str(&format!(" --card {card}"));
        }
        assert_eq!(claim, expected, "{stderr}");
        let cmd: Vec<_> = claim.split_whitespace().skip(1).collect();
        let recovered = common::cm(&api.url, tokens.path(), &cmd);
        assert!(recovered.status.success(), "{:?}", text(&recovered));
        assert!(text(&recovered).0.contains("as claim-1, launch launch-1"));
        let sent = conversation(&api, tokens.path(), BUG, &[CLAIM]);
        let mut body = json!({"launch": "launch-1"});
        if let Some(card) = named {
            body["card"] = json!(card);
        }
        assert_eq!(sent[1].json(), body);
        assert!(stderr.contains(&format!(
            "cm --epoch demo bug-result --lane disputes --claim <claim-id> --commit {COMMIT}"
        )));
    }
}

#[test]
fn commit_is_required_before_any_request() {
    let tokens = tokens();
    let api = StandIn::start(|_, _| (409, problem("nothing_claimable", "unexpected request")));
    let out = command(&api, tokens.path())
        .args(["--card", BUG, "resume"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let stderr = text(&out).1;
    assert!(
        stderr.contains("required arguments") && stderr.contains("--commit"),
        "{stderr}"
    );
    assert!(api.requests().is_empty());
}

#[test]
fn nothing_claimable_is_a_failure_and_ends_the_command() {
    let tokens = tokens();
    let api = StandIn::start(|req, _| match req.path.as_str() {
        CLAIM => (
            409,
            problem("nothing_claimable", "the card could not be claimed"),
        ),
        _ => standard(req, &view(BUG, "bug")),
    });
    let out = answer(&api, tokens.path(), BUG, "resume", ANSWER);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("nothing claimable"),
        "{:?}",
        text(&out)
    );
    let sent = conversation(&api, tokens.path(), BUG, &[START, CLAIM]);
    new_claim(&sent, BUG, &out);
}

#[test]
fn releases_a_claim_for_the_wrong_card_without_writing_an_answer() {
    let tokens = tokens();
    let api = StandIn::start(|req, _| match req.path.as_str() {
        CLAIM => claimed("other", "bug"),
        RELEASE => written(RELEASE, "other"),
        _ => standard(req, &view(BUG, "bug")),
    });
    let otlp = common::telemetry::collector();
    let out = command(&api, tokens.path())
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
        .args([
            "--card",
            BUG,
            "resume",
            "--commit",
            COMMIT,
            "--summary",
            "Answer",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let sent = conversation(&api, tokens.path(), BUG, &[START, CLAIM, RELEASE]);
    new_claim(&sent, BUG, &out);
    let why = sent[3].json()["reason"].as_str().unwrap().to_owned();
    assert!(why.contains(BUG) && why.contains("other"), "{why}");
    assert!(text(&out).1.contains("released"), "{:?}", text(&out));

    use common::telemetry::{attribute, named, spans};
    let all = spans(&otlp, "/v1/traces", "Answer");
    for name in ["cm.start", "cm.claim", "cm.release"] {
        let span = named(&all, name);
        assert_eq!(
            attribute(span, "cm.launch_id")["stringValue"],
            sent[1].json()["launch"]
        );
        assert_eq!(attribute(span, "cm.card")["stringValue"], "other");
        assert_eq!(attribute(span, "cm.lane")["stringValue"], "disputes");
    }
}

#[test]
fn releases_with_the_refusal_and_reports_written_steps() {
    let tokens = tokens();
    for (path, sentence, writes, noted) in [
        (
            NOTE,
            "notes are unavailable for this card",
            &[EVENTS, START, CLAIM, NOTE, RELEASE][..],
            false,
        ),
        (
            RESULT,
            "replace requires a child in front",
            &[EVENTS, START, CLAIM, NOTE, SUBJECT, RESULT, RELEASE],
            true,
        ),
    ] {
        let api = StandIn::start(move |req, _| {
            if req.path == path {
                (409, problem("not_holder", sentence))
            } else {
                standard(req, &view(BUG, "bug"))
            }
        });
        let out = answer(
            &api,
            tokens.path(),
            BUG,
            "replace",
            &["--summary", "Answer"],
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        let sent = conversation(&api, tokens.path(), BUG, writes);
        new_claim(&sent, BUG, &out);
        let why = sent.last().unwrap().json()["reason"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(why.contains(sentence), "{why}");
        let stderr = text(&out).1;
        for expected in [sentence, "claim-1", "released"] {
            assert!(stderr.contains(expected), "{stderr}");
        }
        assert_eq!(stderr.contains("summary was recorded"), noted, "{stderr}");
    }
}

#[test]
fn release_history_keeps_the_transport_diagnostic_without_the_claim_url() {
    let tokens = tokens();
    for (path, step, writes) in [
        (NOTE, "summary note", &[START, CLAIM, NOTE, RELEASE][..]),
        (
            RESULT,
            "answer report",
            &[START, CLAIM, NOTE, RESULT, RELEASE],
        ),
    ] {
        let api = StandIn::start_with(move |req, _| {
            if req.path == path {
                Reply::Disconnect
            } else {
                standard(req, &view(BUG, "bug")).into()
            }
        });
        let out = answer(&api, tokens.path(), BUG, "resume", ANSWER);
        assert!(!out.status.success(), "{:?}", text(&out));
        let sent = conversation(&api, tokens.path(), BUG, writes);
        new_claim(&sent, BUG, &out);
        let release = sent.last().unwrap().json();
        let reason = release["reason"].as_str().unwrap();
        assert!(reason.starts_with(&format!("{step} failed: the API did not answer: ")));
        assert!(reason.contains("error sending request"), "{reason}");
        for private in [&api.url, "claim-1", path] {
            assert!(!reason.contains(private), "{reason}");
        }
    }
}

fn claim_closed() -> (u16, String) {
    (
        409,
        json!({"code": "claim_closed", "card": BUG, "sentence": "the claim is closed"}).to_string(),
    )
}

#[test]
fn lost_or_unusable_result_then_closed_release_reports_uncertainty() {
    let tokens = tokens();
    for result in ["disconnect", "malformed", "unknown key"] {
        let api = StandIn::start_with(move |req, _| match req.path.as_str() {
            RESULT => match result {
                "disconnect" => Reply::Disconnect,
                "malformed" => ok(json!({"repeated": false})).into(),
                _ => {
                    ok(json!({"repeated": false, "receipt": {"kind": "new_receipt"}, "opened": []}))
                        .into()
                }
            },
            RELEASE => claim_closed().into(),
            _ => standard(req, &view(BUG, "bug")).into(),
        });
        let mut cmd = command(&api, tokens.path());
        cmd.args([
            "--card",
            BUG,
            "resume",
            "--commit",
            COMMIT,
            "--summary",
            "Answer",
        ]);
        let mut writes = vec![START, CLAIM, NOTE, RESULT];
        if result == "disconnect" {
            cmd.env("CM_PATIENCE_SECONDS", "2");
            writes.push(RESULT);
        }
        writes.push(RELEASE);
        let out = cmd.output().unwrap();
        assert!(!out.status.success(), "{:?}", text(&out));
        let sent = conversation(&api, tokens.path(), BUG, &writes);
        if result == "disconnect" {
            assert_eq!(sent[4].json(), sent[5].json());
        }
        new_claim(&sent, BUG, &out);
        let stderr = text(&out).1;
        assert!(
            stderr.contains("the answer may have been recorded"),
            "{result}: {stderr}"
        );
        assert!(stderr.contains("refused claim_closed"), "{stderr}");
        assert!(!stderr.contains("cm --epoch demo release"), "{stderr}");
    }
}

#[test]
fn lost_result_stays_uncertain_after_a_retry_is_refused() {
    let tokens = tokens();
    let api = StandIn::start_with(|req, n| match req.path.as_str() {
        RESULT if n == 4 => Reply::Disconnect,
        RESULT => (401, problem("token_expired", "renew the token")).into(),
        RELEASE => claim_closed().into(),
        _ => standard(req, &view(BUG, "bug")).into(),
    });
    let out = command(&api, tokens.path())
        .env("CM_PATIENCE_SECONDS", "2")
        .args([
            "--card",
            BUG,
            "resume",
            "--commit",
            COMMIT,
            "--summary",
            "Answer",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let sent = conversation(
        &api,
        tokens.path(),
        BUG,
        &[START, CLAIM, NOTE, RESULT, RESULT, RELEASE],
    );
    new_claim(&sent, BUG, &out);
    assert_eq!(sent[4].json(), sent[5].json());
    let stderr = text(&out).1;
    assert!(
        stderr.contains("the answer may have been recorded"),
        "{stderr}"
    );
    assert!(stderr.contains("refused token_expired"), "{stderr}");
    assert!(
        stderr.contains("release failed: refused claim_closed"),
        "{stderr}"
    );
    assert!(!stderr.contains("cm --epoch demo release"), "{stderr}");
}

#[test]
fn lost_release_stays_uncertain_after_a_token_refusal() {
    let tokens = tokens();
    let api = StandIn::start_with(|req, n| match req.path.as_str() {
        RESULT => (409, problem("not_holder", "cannot resume this card")).into(),
        RELEASE if n == 5 => Reply::Disconnect,
        RELEASE => (401, problem("token_expired", "renew the token")).into(),
        _ => standard(req, &view(BUG, "bug")).into(),
    });
    let out = command(&api, tokens.path())
        .env("CM_PATIENCE_SECONDS", "2")
        .args([
            "--card",
            BUG,
            "resume",
            "--commit",
            COMMIT,
            "--summary",
            "Answer",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let sent = conversation(
        &api,
        tokens.path(),
        BUG,
        &[START, CLAIM, NOTE, RESULT, RELEASE, RELEASE],
    );
    new_claim(&sent, BUG, &out);
    let release = sent[5].json();
    assert_eq!(sent[6].json(), release);
    let stderr = text(&out).1;
    assert!(
        stderr.contains("release failed: refused token_expired"),
        "{stderr}"
    );
    assert!(
        !stderr.contains("the answer may have been recorded"),
        "{stderr}"
    );
    assert_eq!(
        stderr.lines().last().unwrap(),
        format!(
            "cm --epoch demo release --lane disputes --claim claim-1 --launch {} --reason '{}'",
            sent[1].json()["launch"].as_str().unwrap(),
            release["reason"].as_str().unwrap()
        )
    );
}

#[test]
fn release_retry_receipt_or_closed_claim_ends_recovery() {
    let tokens = tokens();
    for closed in [false, true] {
        let api = StandIn::start_with(move |req, n| match req.path.as_str() {
            RESULT => (409, problem("not_holder", "cannot resume this card")).into(),
            RELEASE if n == 5 => Reply::Disconnect,
            RELEASE if closed => claim_closed().into(),
            _ => standard(req, &view(BUG, "bug")).into(),
        });
        let out = command(&api, tokens.path())
            .env("CM_PATIENCE_SECONDS", "2")
            .args([
                "--card",
                BUG,
                "resume",
                "--commit",
                COMMIT,
                "--summary",
                "Answer",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let sent = conversation(
            &api,
            tokens.path(),
            BUG,
            &[START, CLAIM, NOTE, RESULT, RELEASE, RELEASE],
        );
        new_claim(&sent, BUG, &out);
        assert_eq!(sent[5].json(), sent[6].json());
        let stderr = text(&out).1;
        assert!(stderr.contains("refused not_holder"), "{stderr}");
        assert!(!stderr.contains("cm --epoch demo release"), "{stderr}");
        if closed {
            assert!(
                stderr.contains("release failed: refused claim_closed"),
                "{stderr}"
            );
        } else {
            assert!(stderr.contains("released claim claim-1"), "{stderr}");
        }
    }
}

#[test]
fn unconfirmed_release_ends_with_the_exact_retry_command() {
    let tokens = tokens();
    let api = StandIn::start_with(|req, _| match req.path.as_str() {
        NOTE => (
            409,
            problem("not_holder", "can't write the note; try again\nsecond line"),
        )
            .into(),
        RELEASE => Reply::Disconnect,
        _ => standard(req, &view(CARD, "work")).into(),
    });
    let out = answer(&api, tokens.path(), CARD, "ship", &["--summary", "Answer"]);
    assert!(!out.status.success(), "{:?}", text(&out));
    let sent = conversation(&api, tokens.path(), CARD, &[START, CLAIM, NOTE, RELEASE]);
    new_claim(&sent, CARD, &out);
    let stderr = text(&out).1;
    let last = stderr.lines().last().unwrap();
    assert!(
        last.starts_with("cm --epoch demo release --lane disputes --claim claim-1 --launch "),
        "{stderr}"
    );
    // Parse the printed line as shell would, with a function that displays its arguments.
    let parsed = Command::new("sh")
        .args(["-c", &format!("cm() {{ printf '%s\\n' \"$@\"; }}\n{last}")])
        .output()
        .unwrap();
    assert!(parsed.status.success(), "{:?}", text(&parsed));
    let args = text(&parsed).0;
    assert_eq!(
        args.lines().last(),
        sent.last().unwrap().json()["reason"].as_str()
    );

    // Retry in another process with only the printed arguments to identify the launch.
    let up = StandIn::start(|req, _| written(&req.path, CARD));
    let otlp = common::telemetry::collector();
    let retry = common::cm_command()
        .env("CM_API", &up.url)
        .env("CM_TOKEN_DIR", tokens.path())
        .env("XDG_STATE_HOME", tokens.path().join("empty-cache"))
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
        .args(args.lines())
        .output()
        .unwrap();
    assert!(retry.status.success(), "{:?}", text(&retry));
    assert_eq!(up.requests()[0].json(), sent.last().unwrap().json());
    use common::telemetry::{attribute, named, spans};
    let all = spans(&otlp, "/v1/traces", "second line");
    let release = named(&all, "cm.release");
    assert_eq!(
        attribute(release, "cm.launch_id")["stringValue"],
        sent[1].json()["launch"]
    );
    assert_eq!(attribute(release, "cm.card")["stringValue"], CARD);
}

#[test]
fn replays_the_claims_original_selector_without_recording_a_start() {
    let tokens = tokens();
    for named in [Some(CARD), Some("subject"), None] {
        let seen = working(view(CARD, "work"), "Launch-1", named);
        let api = StandIn::start(move |req, _| match req.path.as_str() {
            CLAIM => {
                let mut expected = json!({"launch": "launch-1"});
                if let Some(named) = named {
                    expected["card"] = json!(named);
                }
                assert_eq!(req.json(), expected);
                let (_, body) = claimed(CARD, "work");
                let mut body: Value = serde_json::from_str(&body).unwrap();
                body["repeated"] = json!(true);
                ok(body)
            }
            _ => standard(req, &seen),
        });
        let out = answer(
            &api,
            tokens.path(),
            CARD,
            "ship",
            &["--summary", "Answer", "--launch", "launch-1"],
        );
        assert!(out.status.success(), "{:?}", text(&out));
        let sent = conversation(&api, tokens.path(), CARD, &[CLAIM, NOTE, RESULT]);
        assert_eq!(sent[2].json(), json!({"note": "Answer"}));
        assert_eq!(sent[3].json()["revision"], revision());
    }
}

#[test]
fn retries_with_the_printed_launch_after_a_lost_claim_reply() {
    let tokens = tokens();
    for cancel in [false, true] {
        let launch = RefCell::new(String::new());
        let (reached, claim_requested) = mpsc::channel();
        let (finish, cancel_finished) = mpsc::channel();
        let api = StandIn::start_with(move |req, n| match n {
            2 => {
                launch.replace(req.json()["launch"].as_str().unwrap().to_owned());
                if cancel && reached.send(()).is_ok() {
                    cancel_finished
                        .recv_timeout(Duration::from_secs(10))
                        .unwrap();
                }
                Reply::Disconnect
            }
            3 => ok(working(view(BUG, "bug"), &launch.borrow(), Some(BUG))).into(),
            _ => standard(req, &view(BUG, "bug")).into(),
        });
        let first = if cancel {
            let mut child = command(&api, tokens.path())
                .args([
                    "--card",
                    BUG,
                    "resume",
                    "--commit",
                    COMMIT,
                    "--summary",
                    "Answer",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let requested = claim_requested.recv_timeout(Duration::from_secs(10));
            let killed = child.kill();
            let out = child.wait_with_output().unwrap();
            finish.send(()).ok();
            requested.unwrap();
            killed.unwrap();
            out
        } else {
            answer(&api, tokens.path(), BUG, "resume", ANSWER)
        };
        assert!(!first.status.success());
        let first_sent = conversation(&api, tokens.path(), BUG, &[START, CLAIM]);
        new_claim(&first_sent, BUG, &first);
        let body = first_sent[2].json();
        let launch = body["launch"].as_str().unwrap();
        let second = answer(
            &api,
            tokens.path(),
            BUG,
            "resume",
            &["--launch", launch, "--summary", "Answer"],
        );
        assert!(second.status.success(), "{:?}", text(&second));
        let sent = api.requests();
        assert_eq!(sent.len(), 7);
        assert_eq!(sent[3].path, first_sent[0].path);
        assert_eq!(sent[3].method, "GET");
        assert!(sent[3].header("authorization") == first_sent[0].header("authorization"));
        assert_eq!(sent[4].path, CLAIM);
        assert_eq!(sent[4].json(), body);
        assert_eq!(sent[5].path, NOTE);
        assert_eq!(sent[6].path, RESULT);
        for req in &sent[4..] {
            assert_eq!(req.method, "POST");
            assert!(req.header("authorization") == first_sent[1].header("authorization"));
        }
    }
}

#[test]
fn a_bug_result_word_needs_a_one_line_reason_before_any_request() {
    let tokens = tokens();
    let api = held_bug(vec![child(1, BUG, true, COMMIT)]);
    let run = |extra: &[&str]| {
        let args = ["--epoch", "demo", "bug-result", "--lane", "disputes"];
        let holder = ["--claim", "claim-1", "--commit", COMMIT];
        let out = common::cm(
            &api.url,
            tokens.path(),
            &[&args[..], &holder, extra].concat(),
        );
        assert!(!out.status.success(), "{extra:?}: {:?}", text(&out));
        text(&out).1
    };
    for word in ["resume", "replace"] {
        for (extra, wanted) in [
            (&[][..], "Add --reason \"…\": it is what"),
            (&["--reason", " "], "Add --reason \"…\": it is what"),
            (&["--reason", "a\nb"], "Add --reason \"…\" on one line"),
        ] {
            let said = run(&[&[word], extra].concat());
            assert!(said.contains(wanted), "{said}");
        }
    }
    // A lane's bug card gives no word, so it has none to explain.
    assert!(run(&["--reason", "Fixed."]).contains("<RESULT>"));
    assert!(api.requests().is_empty());
}

#[test]
fn an_answer_to_a_cards_bug_needs_a_one_line_summary_before_the_claim() {
    let tokens = tokens();
    for word in ["resume", "replace"] {
        for (extra, wanted) in [
            (&[][..], "Add --summary \"…\": it is what"),
            (&["--summary", " "], "Add --summary \"…\": it is what"),
            (&["--summary", "a\nb"], "Add --summary \"…\" on one line"),
        ] {
            let api = StandIn::start(|req, _| standard(req, &view(BUG, "bug")));
            let out = answer(&api, tokens.path(), BUG, word, extra);
            assert!(!out.status.success(), "{:?}", text(&out));
            assert!(text(&out).1.contains(wanted), "{:?}", text(&out));
            conversation(&api, tokens.path(), BUG, &[]);
        }
    }
}
