//! The commands an adjudicator works a decision through, against a stand-in for the API:
//! `yields`, `moves`, `packet` without a generation, `queue`, `decide` and `escalate`, and
//! the `adjudicate` token they send a move with.

#![allow(clippy::disallowed_methods)]

mod common;
#[path = "adjudicate/why.rs"]
mod why_card;

use std::path::{Path, PathBuf};
use std::process::Output;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{Request, StandIn, cm, cm_command, commit, problem, repository, text, token};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const YIELD: &str = "a~bug~1";

/// The line of the card the yield is filed on.
const LINE: &str = "/v1/epochs/demo/cards/a/line";

/// The round-two verdict that filed the yield: its gate's view holds it, and so does the
/// yield's, whose opening write it is.
fn filing() -> Value {
    json!({"seq": 50, "at": 100, "actor": "peer", "verb": "verdict",
        "event": {"verb": "verdict", "card": "a~peer~2", "generation": 1, "verdict": "fix",
            "findings": [{"row": "edges", "text": "round two: still no test for the empty lane"}]},
        "receipt": {"kind": "judged", "card": "a~peer~2", "verdict": "fix"},
        "opened": [YIELD]})
}

fn yield_view() -> Value {
    json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": 0, "generation": 0, "notes": [],
        "role": {"kind": "bug", "why": "cap_rounds",
            "reason": "Round two said fix: no test covers the empty lane.",
            "filed": {"kind": "hand", "body": "ab12"}},
        "seat": {"band": "bug", "position": 1},
        "standing": {"kind": "planned"}, "submissions": 0},
        "history": [filing()],
        "line": {"card": YIELD, "lane": "disputes", "stale": [], "state": "planned",
            "subject": "a", "waits_on": []},
        "lineage": "l-1"})
}

/// The work card: its two submissions, each opening its gates. Its view holds no verdict,
/// since a verdict's receipt names the gate.
fn subject_view() -> Value {
    json!({"detail": {"counters": {"asks": 0, "attempts": 1, "replaced": 0, "rounds": 2},
        "edits": 0, "generation": 1, "notes": [],
        "role": {"commits": [], "file": {"hash": "00", "reference": "cmrn:demo:card/a@0123456789abcdef0123456789abcdef01234567"},
            "kind": "work", "moves": 0, "pin": 1, "relies_on": []},
        "seat": {"band": "work", "position": 2},
        "standing": {"kind": "planned"}, "submissions": 2},
        "history": [
            {"seq": 30, "at": 90, "actor": "build", "verb": "submit",
                "event": {"verb": "submit", "card": "a", "generation": 1,
                    "revision": {"kind": "commit", "commit": "feedface00"}, "adopts": []},
                "receipt": {"kind": "submitted", "card": "a", "submission": 1},
                "opened": ["a~review~1"]},
            {"seq": 40, "at": 96, "actor": "build", "verb": "submit",
                "event": {"verb": "submit", "card": "a", "generation": 1,
                    "revision": {"kind": "commit", "commit": "feedface01"}, "adopts": []},
                "receipt": {"kind": "submitted", "card": "a", "submission": 2},
                "opened": ["a~review~2", "a~peer~2"]}],
        "line": {"card": "a", "lane": "build", "stale": [], "state": "planned", "waits_on": []},
        "lineage": "l-1"})
}

fn gate_view(card: &str, submission: u32, verdict: Value) -> Value {
    json!({"detail": {"counters": {"asks": 0, "attempts": 1, "replaced": 0, "rounds": 0},
        "edits": 0, "generation": 1, "notes": [],
        "role": {"kind": "after", "gate": "review", "stage": 0, "submission": submission,
            "read": {"kind": "commit", "commit": "feedface00"}, "pin": 1, "moves": 0},
        "seat": {"band": "gate", "position": 1},
        "standing": {"kind": "judged", "verdict": verdict["event"]["verdict"]},
        "submissions": 1},
        "history": [verdict],
        "line": {"card": card, "lane": "review", "stale": [], "state": "shipped",
            "subject": "a", "waits_on": []},
        "lineage": "l-1"})
}

fn judged(seq: u64, card: &str, verdict: &str, findings: Value) -> Value {
    json!({"seq": seq, "at": 90 + seq, "actor": "review", "verb": "verdict",
        "event": {"verb": "verdict", "card": card, "generation": 1, "verdict": verdict,
            "findings": findings},
        "receipt": {"kind": "judged", "card": card, "verdict": verdict},
        "opened": []})
}

/// A card's view as the stand-in serves it.
fn card(name: &str) -> Option<Value> {
    Some(match name {
        YIELD => yield_view(),
        "a" => subject_view(),
        "a~review~1" => gate_view(
            name,
            1,
            judged(
                35,
                name,
                "fix",
                json!([{"row": "edges", "text": "no test for the empty lane"}]),
            ),
        ),
        "a~review~2" => gate_view(
            name,
            2,
            judged(
                45,
                name,
                "fix",
                json!([{"row": "stated", "text": "the lane's name is unchecked"}]),
            ),
        ),
        "a~peer~2" => gate_view(name, 2, filing()),
        _ => return None,
    })
}

const WRITTEN: &str =
    r#"{"repeated":false,"receipt":{"kind":"cancelled","cards":["a"]},"opened":[]}"#;
const FILED: &str = r#"{"repeated":false,"receipt":{"kind":"filed","bug":"a~bug~1~bug~1"},"opened":["a~bug~1~bug~1"]}"#;

/// The stand-in an adjudicator's commands read and write: the cards' views, and a move,
/// answered with `written`.
fn api_answering(written: &'static str) -> StandIn {
    with_refusals(Vec::new(), (200, written.to_owned()))
}

/// As `api_answering`, `a`'s line holding `refusals`, and a move answered with `answer`.
fn with_refusals(refusals: Vec<Value>, answer: (u16, String)) -> StandIn {
    StandIn::start(move |req: &Request, _| {
        if common::events_read(req) {
            let page = json!({"lineage": "l-1", "page": "all", "entries": []});
            return (200, page.to_string());
        }
        let path = req.path.as_str();
        if path == LINE {
            let caps: Vec<_> = refusals
                .iter()
                .filter(|r| r["why"] == "cap_rounds")
                .collect();
            let line = json!({"line": "a", "answers": [], "refusals_since": caps,
                "cards": [{"card": "a", "seq": 1, "version": 1, "lane": "build",
                    "state": "planned", "refusals": refusals}]});
            return (200, line.to_string());
        }
        let viewed = path.strip_prefix("/v1/epochs/demo/cards/").and_then(card);
        match (req.method.as_str(), path, viewed) {
            ("GET", _, Some(view)) => (200, view.to_string()),
            ("POST", "/v1/epochs/demo/yields/a~bug~1/moves", _) => answer.clone(),
            _ => (404, problem("unknown_card", path)),
        }
    })
}

fn api() -> StandIn {
    api_answering(WRITTEN)
}

fn json_of(out: &Output) -> Value {
    assert!(out.status.success(), "{:?}", text(out));
    serde_json::from_slice(&out.stdout).expect("--json prints one JSON value and nothing else")
}

/// The claims of the bearer token a request carried.
fn bearer(req: &Request) -> Value {
    let token = req
        .header("authorization")
        .unwrap()
        .strip_prefix("Bearer ")
        .unwrap();
    let body = token.split('.').nth(1).unwrap();
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap()
}

fn sha256(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn help_lists_the_six_commands() {
    let out = cm("http://127.0.0.1:1", Path::new("/nonexistent"), &["--help"]);
    let (help, _) = text(&out);
    for command in ["yields", "moves", "packet", "queue", "decide", "escalate"] {
        assert!(
            help.lines()
                .any(|l| l.trim_start().starts_with(&format!("{command} "))),
            "{command} missing from:\n{help}"
        );
    }
}

#[test]
fn decide_help_explains_replace_and_refusals() {
    let api = api();
    let dir = tempfile::tempdir().unwrap();
    for flag in ["-h", "--help"] {
        let out = cm(&api.url, dir.path(), &["decide", flag]);
        let (help, _) = text(&out);
        assert!(out.status.success(), "{help}");
        for part in [
            "replace --file a-2.md --at HEAD --on build",
            "counts failed builds on the subject's line",
            "runs out of review rounds",
            "Preflight returns do not count",
            "retry with the new commit",
            "stopped line or unlisted move, use `cm escalate`",
        ] {
            assert!(help.contains(part), "{help}");
        }
    }
    assert!(api.requests().is_empty());
}

#[test]
fn an_adjudicate_token_is_bound_to_its_epoch() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "adjudicate", None);
    let file = dir.path().join("demo/@adjudicate.jwt");
    let token = std::fs::read_to_string(file).unwrap();
    let body = token.trim().split('.').nth(1).unwrap();
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
    assert_eq!(claims["scopes"], crate::common::scopes("adjudicate"));
    assert_eq!(claims["epoch"], "demo");
    assert!(claims.get("lane").is_none(), "{claims}");
    let key = dir.path().join("signing.pem");
    let args = [
        "--epoch",
        "demo",
        "token",
        "mint",
        "--key",
        key.to_str().unwrap(),
        "--template",
        "adjudicator",
        "--lane",
        "build",
        "--for",
        "1h",
    ];
    let out = cm("http://127.0.0.1:1", dir.path(), &args);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("these scopes do not take --lane"));
}

#[test]
fn yields_lists_the_inbox_oldest_first() {
    let listed = json!({"yields": [
        {"card": YIELD, "kind": "round_cap", "lane": "disputes", "subject": "a", "opened": 41, "age": 60},
        {"card": "b~bug~1", "kind": "disputes", "lane": "disputes", "subject": "b", "opened": 42, "age": 30},
        {"card": "build~bug~2", "kind": "lane_fault", "lane": "disputes", "subject_lane": "build"}]});
    let given = listed.clone();
    let api = StandIn::start(move |_, _| (200, given.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(&api.url, dir.path(), &["--epoch", "demo", "yields"]);
    let (plain, _) = text(&out);
    assert_eq!(
        plain,
        "a~bug~1 round_cap (disputes) on a, opened at 41, 60s ago\n\
         b~bug~1 disputes (disputes) on b, opened at 42, 30s ago\n\
         build~bug~2 lane_fault (disputes) on lane build, its opening write no longer kept\n"
    );
    assert_eq!(
        json_of(&cm(
            &api.url,
            dir.path(),
            &["--epoch", "demo", "--json", "yields"]
        )),
        listed
    );
    let requests = api.requests();
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/v1/epochs/demo/yields");
    assert_eq!(
        bearer(&requests[0])["scopes"],
        crate::common::scopes("read")
    );
}

#[test]
fn moves_lists_the_enabled_and_the_refused() {
    let listed = json!({"card": YIELD, "kind": "round_cap",
        "moves": [
            {"move": "drop", "step": "cancel_card", "card": "a", "dependents": "cancel",
                "writes": serde_json::from_str::<Value>(WRITTEN).unwrap()},
            {"move": "replace", "step": "replace_card", "card": "a",
                "writes": {"repeated": false, "receipt": {"kind": "claimed", "card": YIELD, "generation": 1}, "opened": []}},
            {"move": "escalate", "step": "file_bug", "card": YIELD,
                "writes": {"repeated": false, "receipt": {"kind": "filed", "bug": "a~bug~1~bug~1"}, "opened": ["a~bug~1~bug~1"]}}],
        "refused": [{"move": "resume", "step": "force_card", "card": YIELD, "code": "not_closed"}]});
    let given = listed.clone();
    let api = StandIn::start(move |_, _| (200, given.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "moves", "--card", YIELD],
    );
    assert_eq!(
        text(&out).0,
        "a~bug~1 round_cap\n\
         move drop (dependents cancel): cancel_card a\n\
         move replace: replace_card a\n\
         move escalate: file_bug a~bug~1\n\
         refused resume: force_card a~bug~1: not_closed\n"
    );
    let args = ["--epoch", "demo", "--json", "moves", "--card", YIELD];
    assert_eq!(json_of(&cm(&api.url, dir.path(), &args)), listed);
    assert_eq!(
        api.requests()[0].path,
        "/v1/epochs/demo/yields/a~bug~1/moves"
    );
    assert_eq!(api.requests()[0].method, "GET");
}

#[test]
fn queue_gives_the_claim_order_and_each_hold() {
    let listed = json!({"lane": "build", "cards": [
        {"position": 1, "card": "a", "seat": {"band": "work", "position": 2}, "claimable": true},
        {"position": 2, "card": "b", "seat": {"band": "work", "position": 3}, "claimable": false,
            "hold": {"kind": "waits", "cards": ["a"]}},
        {"position": 3, "card": "c", "seat": {"band": "work", "position": 4}, "claimable": false,
            "hold": {"kind": "capped", "counter": "rounds"}}]});
    let given = listed.clone();
    let api = StandIn::start(move |_, _| (200, given.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "queue", "--lane", "build"],
    );
    assert_eq!(
        text(&out).0,
        "build: 3 cards\n1 a work/2 claimable\n2 b work/3 held: waits on a\n3 c work/4 held: capped on rounds\n"
    );
    let args = ["--epoch", "demo", "--json", "queue", "--lane", "build"];
    assert_eq!(json_of(&cm(&api.url, dir.path(), &args)), listed);
    assert_eq!(api.requests()[0].path, "/v1/epochs/demo/lanes/build/queue");
}

fn release_waits(answer: &str) -> Value {
    let met = answer == "yes";
    let mut reading = json!({"answer": answer, "start": 20, "pass": 3, "since": 10});
    if answer == "unknown" {
        reading["reason"] = json!("unavailable");
    } else {
        reading["seen"] = json!("1.2.3");
    }
    json!([
        {"released": "lib", "version": "1.2.3", "met": met, "facts": [
            {"key": "lib-1", "kind": "released", "row": "lib", "repo": "o/lib",
             "version": "1.2.3", "since": 10, "answer": answer, "last": reading}
        ]},
        {"live": "app", "met": met, "facts": [
            {"key": "app-1", "kind": "live", "row": "app", "repo": "o/app",
             "card": "seed", "commit": "abc123", "since": 10, "answer": answer, "last": reading}
        ]}
    ])
}

#[test]
fn card_board_queue_demand_and_why_keep_outside_waits() {
    let dir = tempfile::tempdir().unwrap();
    for scope in ["read", "run"] {
        token(dir.path(), "demo", scope, None);
    }
    let dates = json!([
        {"after": "2026-01-01T00:00:00Z", "met": true},
        {"after": "2027-01-01T00:00:00Z", "met": false}
    ]);
    for (waits, status) in [
        (None, "claimable"),
        (Some(json!([])), "claimable"),
        (Some(dates), "held: waiting for a date"),
        (Some(release_waits("yes")), "claimable"),
        (Some(release_waits("no")), "held"),
        (Some(release_waits("unknown")), "held"),
    ] {
        let held = status != "claimable";
        let mut view = subject_view();
        let mut queue: Value = serde_json::from_str(&common::queue("build", &["a"])).unwrap();
        let mut lane = json!({"lane": "build", "claimable": ["a"], "capacity_left": 1,
            "starts_pending": 0, "starts_unclaimed": 0});
        if let Some(waits) = &waits {
            view["line"]["outside"] = waits.clone();
            queue["cards"][0]["outside"] = waits.clone();
            lane["outside"] = if waits == &json!([]) {
                json!({})
            } else {
                json!({"a": waits})
            };
        }
        if held {
            queue["cards"][0]["claimable"] = json!(false);
            queue["cards"][0]["hold"] = json!({"kind": "outside"});
            lane["claimable"] = json!([]);
        }
        let mut board: Value = serde_json::from_str(&common::empty_board()).unwrap();
        board["cards"] = json!([view["line"]]);
        let demand = json!({"lanes": [lane]});
        let api = StandIn::start(move |req, _| match req.path.split('?').next().unwrap() {
            "/v1/epochs/demo/cards/a" => (200, view.to_string()),
            "/v1/epochs/demo/board" => (200, board.to_string()),
            "/v1/epochs/demo/lanes/build/queue" => (200, queue.to_string()),
            "/v1/epochs/demo/demand" => (200, demand.to_string()),
            "/health" => (200, common::HEALTH.to_owned()),
            _ => (404, problem("no_path", "no such route")),
        });
        let read = |args: &[&str]| {
            let out = cm_command()
                .env("CM_API", &api.url)
                .env("CM_TOKEN_DIR", dir.path())
                .env("XDG_CONFIG_HOME", dir.path())
                .args(["--epoch", "demo", "--json"])
                .args(args)
                .output()
                .unwrap();
            json_of(&out)
        };
        let queued = read(&["queue", "--lane", "build"]);
        let row = &queued["cards"][0];
        assert_eq!(row["claimable"], !held);
        let expected = waits.filter(|w| w != &json!([]));
        for line in [
            &read(&["card", "show", "--card", "a"])["line"],
            &read(&["board"])["cards"][0],
            &read(&["why", "a"])["steps"][0],
            row,
        ] {
            assert_eq!(line["card"], "a");
            assert_eq!(line.get("outside"), expected.as_ref());
        }
        assert_eq!(read(&["demand"])["lanes"][0], lane);
        if held {
            assert_eq!(row["hold"]["kind"], "outside");
        }
        let args = ["--epoch", "demo", "queue", "--lane", "build"];
        let out = cm(&api.url, dir.path(), &args);
        assert_eq!(
            text(&out).0,
            format!("build: 1 cards\n1 a work/1 {status}\n")
        );
    }
}

#[test]
fn events_keep_facts_and_the_waits_added_and_dropped_by_a_repin() {
    let page = json!({"lineage": "l-1", "page": "all", "entries": [
        {"seq": 1, "at": 1, "actor": "planner", "verb": "repin",
         "event": {"verb": "repin", "from": "old", "file": {"reference": "new", "hash": "00"}},
         "receipt": {"kind": "repinned", "card": "a", "pin": "new",
            "added": [{"after": "2027-01-01T00:00:00Z"}],
            "dropped": [{"after": "2026-01-01T00:00:00Z"}]}},
        {"seq": 2, "at": 2, "actor": "clock", "verb": "fact",
         "event": {"verb": "fact", "source": "clock", "target": "a", "value": false},
         "receipt": {"kind": "fact"}}
    ]});
    assert_eq!(json_of(&events(&page)), page);
}

fn events(page: &Value) -> Output {
    let body = page.to_string();
    let api = StandIn::start(move |_, _| (200, body.clone()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let args = ["--epoch", "demo", "--json", "events", "--all"];
    cm(&api.url, dir.path(), &args)
}

#[test]
fn events_keep_claim_readings_fact_changes_and_repin_receipts() {
    let reading = json!({"answer":"yes", "start":20, "pass":3, "since":20, "seen":"1.2.3"});
    let mut page = json!({"lineage":"l-1", "page":"all", "entries":[
        {"seq":1, "at":21, "actor":"runner", "verb":"fact",
         "event":{"verb":"fact", "source":"released", "target":"lib-1",
                  "previous":"unknown", "reading":reading},
         "receipt":{"kind":"fact"}},
        {"seq":2, "at":22, "actor":"builder", "verb":"claim",
         "event":{"verb":"claim", "lane":"build", "launch":"l-2", "card":"a"},
         "receipt":{"kind":"claimed", "card":"a", "generation":1}},
        {"seq":3, "at":23, "actor":"planner", "verb":"repin",
         "event":{"verb":"repin", "from":"old", "file":{"reference":"new","hash":"00"}},
         "receipt":{"kind":"repinned", "card":"b", "pin":"new",
                    "added":[{"released":"lib","version":"1.2.3"}], "dropped":[{"live":"app"}]}},
        {"seq":4, "at":24, "actor":"planner", "verb":"cancel",
         "receipt":{"kind":"cancelled", "cards":["b"], "repin":["c"]}},
        {"seq":5, "at":25, "actor":"admin", "verb":"force",
         "receipt":{"kind":"forced", "card":"a", "generation":2, "repin":["d"],
                    "counters":{"asks":0,"attempts":1,"replaced":0,"rounds":0},
                    "state":{"kind":"planned"}}}
    ]});
    assert_eq!(json_of(&events(&page)), page);
    page["entries"][1]["event"]["readings"] = json!({});
    assert_eq!(json_of(&events(&page)), page);
    page["entries"][1]["event"]["readings"] = json!({"lib-1":reading});
    assert_eq!(json_of(&events(&page)), page);

    page["entries"][4]["receipt"]["extra"] = json!(true);
    let out = events(&page);
    assert!(!out.status.success());
    let err = text(&out).1;
    assert!(err.contains("$.entries[4].receipt.extra"), "{err}");
}

#[test]
fn demand_names_an_unknown_key_inside_a_date_wait() {
    let demand = json!({"lanes": [{"lane": "build", "claimable": [],
        "starts_pending": 0, "starts_unclaimed": 0,
        "outside": {"a": [{"after": "2027-01-01T00:00:00Z", "met": false, "extra": 1}]}}]});
    let api = StandIn::start(move |_, _| (200, demand.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "run", None);
    let out = cm(&api.url, dir.path(), &["--epoch", "demo", "demand"]);
    assert!(!out.status.success());
    let err = text(&out).1;
    assert!(err.contains("$.lanes[0].outside.a[0].extra"), "{err}");
}

/// A yield with no claim packet: the packet is built from its view, its subject's and those of
/// the gates their histories name, with the bug card's text, both histories, every round's
/// findings from every gate (the verdict the yield and its gate both hold shown once) and each
/// submission's revision, and the hash is of exactly the text shown.
#[test]
fn a_packet_without_a_generation_is_built_and_hashed() {
    let api = api();
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "packet", "--card", YIELD],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let (plain, _) = text(&out);
    let (shown, last) = plain.trim_end().rsplit_once('\n').unwrap();
    let shown = format!("{shown}\n");
    let hash = last.strip_prefix("sha256 ").unwrap();
    assert_eq!(hash, sha256(&shown));
    for part in [
        "Round two said fix: no test covers the empty lane.",
        "## The card it is filed on",
        r#"{"row":"edges","text":"no test for the empty lane"}"#,
        r#"{"row":"stated","text":"the lane's name is unchecked"}"#,
        "event 35: a~review~1 generation 1 fix",
        "event 45: a~review~2 generation 1 fix",
        r#"event 30: a generation 1: {"commit":"feedface00","kind":"commit"}"#,
        r#"event 40: a generation 1: {"commit":"feedface01","kind":"commit"}"#,
        "cmrn:demo:card/a@0123456789abcdef0123456789abcdef01234567",
        r#""seq":50"#,
        r#"{"card":"a~peer~2","#,
    ] {
        assert!(shown.contains(part), "{part} missing from:\n{shown}");
    }
    assert_eq!(
        shown.matches("event 50: a~peer~2 generation 1 fix").count(),
        1,
        "a verdict two views hold is shown once:\n{shown}"
    );
    let findings = shown.split("## Findings").nth(1).unwrap();
    let order: Vec<usize> = ["event 35", "event 45", "event 50"]
        .iter()
        .map(|e| findings.find(e).unwrap())
        .collect();
    assert!(
        order.is_sorted(),
        "findings in the order written:\n{findings}"
    );
    let args = ["--epoch", "demo", "--json", "packet", "--card", YIELD];
    let read = json_of(&cm(&api.url, dir.path(), &args));
    assert_eq!(read["packet"], shown.as_str());
    assert_eq!(read["hash"], hash);
    assert_eq!(read["yield"], yield_view());
    assert_eq!(read["subject"], subject_view());
    let named: Vec<&str> = read["named"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| g["line"]["card"].as_str().unwrap())
        .collect();
    assert_eq!(named, ["a~peer~2", "a~review~1", "a~review~2"]);
    let paths: Vec<String> = api.requests().iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        paths[..5],
        [
            "/v1/epochs/demo/cards/a~bug~1",
            "/v1/epochs/demo/cards/a",
            "/v1/epochs/demo/cards/a~peer~2",
            "/v1/epochs/demo/cards/a~review~1",
            "/v1/epochs/demo/cards/a~review~2"
        ]
    );
}

const FILE: &str = "one\ntwo\nthree\n";

fn why(commit: &str) -> String {
    format!(
        r#"dependents = "cancel"
rule = "ruling 236: \"a round-two fix is the operator's\""
confidence = "medium"
falsifier = "a third review that passes would prove this wrong"

[yield]
card = "a~bug~1"
generation = 0
revision = 41

[[evidence]]
kind = "commit"
ref = "{short}"
says = "the change the review judged"

[[evidence]]
kind = "path"
ref = "src/lib.rs:2-3@{commit}"
says = "the lines the finding names"

[[evidence]]
kind = "commit"
ref = "o/r@{commit}"
says = "the same commit, by its repository"

[[evidence]]
kind = "event"
ref = "41"
says = "the filing"

[[alternatives]]
move = "escalate"
why_not = "the ruling settles it"
"#,
        short = &commit[..10]
    )
}

/// The hash `cm packet --card` gives for the yield: what an adjudicator read.
fn read_hash(url: &str, tokens: &Path) -> String {
    let args = ["--epoch", "demo", "--json", "packet", "--card", YIELD];
    json_of(&cm(url, tokens, &args))["hash"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn decide(url: &str, tokens: &Path, cwd: &Path, args: &[&str]) -> Output {
    cm_command()
        .current_dir(cwd)
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .env("XDG_STATE_HOME", cwd.join("state"))
        .env("CM_MODEL", "opus")
        .env("CM_EFFORT", "high")
        .env("CLAUDE_CODE_SESSION_ID", "session-1")
        .env_remove("CODEX_THREAD_ID")
        .args(args)
        .output()
        .unwrap()
}

/// `decide` sends the why word for word, after `move` cm adds, with cm's provenance after
/// it: the model, effort and session from the environment, the hash of the packet `cm
/// packet` shows, and each citation's full commit. It is sent with the adjudicate token.
#[test]
fn decide_sends_the_why_with_its_provenance() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src/lib.rs", FILE)]);
    let sha = commit(&work, &[("README", "r\n")], "second");
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "read", None);
    token(&tokens, "demo", "adjudicate", None);
    let written = why(&sha);
    let file = dir.path().join("why.toml");
    std::fs::write(&file, &written).unwrap();
    let api = api();
    let checkout = format!("o/r={}", work.display());
    let hash = read_hash(&api.url, &tokens);
    let args = [
        "--epoch",
        "demo",
        "--json",
        "decide",
        "--card",
        YIELD,
        "drop",
        "--why-file",
        file.to_str().unwrap(),
        "--checkout",
        &checkout,
        "--packet-sha256",
        &hash,
    ];
    let out = decide(&api.url, &tokens, &work, &args);
    assert_eq!(
        json_of(&out),
        serde_json::from_str::<Value>(WRITTEN).unwrap()
    );

    let requests = api.requests();
    let sent = requests.iter().find(|r| r.method == "POST").unwrap();
    assert_eq!(sent.path, "/v1/epochs/demo/yields/a~bug~1/moves");
    let claims = bearer(sent);
    assert_eq!(
        (&claims["scopes"], claims["epoch"].as_str()),
        (&crate::common::scopes("adjudicate"), Some("demo"))
    );
    let body = sent.json();
    assert_eq!(body.as_object().unwrap().len(), 1, "{body}");
    let sent_why = body["why"].as_str().unwrap();
    let kept = format!("move = \"drop\"\n{written}\n");
    assert!(sent_why.starts_with(&kept), "{sent_why}");
    let doc: toml::Table = toml::from_str(sent_why).unwrap();
    let provenance = &doc["provenance"];
    assert_eq!(provenance["model"].as_str(), Some("opus"));
    assert_eq!(provenance["effort"].as_str(), Some("high"));
    assert_eq!(provenance["session"].as_str(), Some("session-1"));
    assert_eq!(
        provenance["session_from"].as_str(),
        Some("CLAUDE_CODE_SESSION_ID")
    );
    assert!(
        provenance["cm"]
            .as_str()
            .unwrap()
            .starts_with(env!("CARGO_PKG_VERSION"))
    );
    let resolved = provenance["resolved"].as_table().unwrap();
    assert_eq!(resolved[&sha[..10]].as_str(), Some(sha.as_str()));
    assert_eq!(
        resolved[&format!("src/lib.rs:2-3@{sha}")].as_str(),
        Some(sha.as_str())
    );
    assert_eq!(resolved[&format!("o/r@{sha}")].as_str(), Some(sha.as_str()));
    assert_eq!(resolved.len(), 3, "the event is no commit: {resolved:?}");

    assert_eq!(provenance["packet_sha256"].as_str(), Some(hash.as_str()));
}

const NEW_PATH: &str = "cards/demo/renamed.md";
const NEW_TEXT: &str = "+++\ntitle = \"Cover the empty lane\"\nclasses = [\"change\"]\nrepo = \"o/r\"\nrelies_on = []\n+++\n";

struct Replacement {
    work: PathBuf,
    tokens: PathBuf,
    at: String,
}

impl Replacement {
    fn new(dir: &Path) -> Self {
        let work = repository(
            dir,
            &[
                (NEW_PATH, NEW_TEXT),
                ("why.toml", "rule = 'add the test'\n"),
            ],
        );
        let at = common::sh(&work, &["rev-parse", "HEAD"]);
        let tokens = dir.join("tokens");
        token(&tokens, "demo", "read", None);
        token(&tokens, "demo", "adjudicate", None);
        Self { work, tokens, at }
    }

    fn run(&self, api: &StandIn, at: &str, hash: &str) -> Output {
        decide(
            &api.url,
            &self.tokens,
            &self.work,
            &[
                "--epoch",
                "demo",
                "--json",
                "decide",
                "--card",
                YIELD,
                "replace",
                "--file",
                NEW_PATH,
                "--at",
                at,
                "--on",
                "build",
                "--why-file",
                "why.toml",
                "--packet-sha256",
                hash,
            ],
        )
    }
}

/// The round cap that filed the yield, as the line read gives it.
fn capped() -> Value {
    json!({"card": "a", "bug": YIELD, "why": "cap_rounds", "seq": 50, "at": 100,
        "reason": "Round two said fix: no test covers the empty lane."})
}

#[test]
fn replace_sends_the_published_front_child_and_why_after_one_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let new = Replacement::new(dir.path());
    std::fs::write(new.work.join(NEW_PATH), "uncommitted").unwrap();
    let shipped = json!({"repeated":false, "opened":[], "receipt":{"kind":"forced",
        "card":YIELD, "generation":1, "counters":yield_view()["detail"]["counters"],
        "state":{"kind":"forced","submission":{"adopts":[],"result":"replace"}}}});
    let api = with_refusals(vec![capped()], (200, shipped.to_string()));
    let hash = read_hash(&api.url, &new.tokens);
    let before = api.requests().len();
    assert_eq!(json_of(&new.run(&api, &new.at, &hash)), shipped);
    let requests = api.requests();
    let first: Vec<&str> = requests[before..].iter().map(|r| r.path.as_str()).collect();
    assert_eq!(first[..2], ["/v1/epochs/demo/cards/a~bug~1", LINE]);
    for read in &requests[before..requests.len() - 1] {
        assert_eq!(read.method, "GET");
        assert_eq!(bearer(read)["scopes"], crate::common::scopes("read"));
    }
    let sent = requests.last().unwrap();
    assert_eq!(sent.method, "POST");
    assert_eq!(sent.path, "/v1/epochs/demo/yields/a~bug~1/moves");
    assert_eq!(bearer(sent)["scopes"], crate::common::scopes("adjudicate"));
    let body = sent.json();
    assert_eq!(
        body["card"],
        json!({"front":true, "follows":"a", "lane":"build", "file":{
            "commit":new.at, "path":NEW_PATH, "hash":sha256(NEW_TEXT), "text":NEW_TEXT
        }})
    );
    let why: toml::Table = toml::from_str(body["why"].as_str().unwrap()).unwrap();
    assert_eq!(why["move"].as_str(), Some("replace"));
    assert_eq!(why["rule"].as_str(), Some("add the test"));
    assert_eq!(
        why["provenance"]["packet_sha256"].as_str(),
        Some(hash.as_str())
    );
    assert_eq!(why["provenance"]["session"].as_str(), Some("session-1"));
}

#[test]
fn replace_counts_the_subject_even_when_renamed_and_never_files_a_stop() {
    let dir = tempfile::tempdir().unwrap();
    let new = Replacement::new(dir.path());
    let pre = json!({"card": "a", "bug": "a~bug~0", "why": "refusal", "seq": 2, "at": 60,
        "reason": "fizzle: missing example"});
    let another = json!({"card": "a", "bug": "a~bug~2", "why": "cap_rounds", "seq": 51, "at": 120,
        "reason": "The empty lane still fails."});
    let api = with_refusals(vec![pre, capped(), another], (200, WRITTEN.to_owned()));
    // The line stops before even reading the why.
    std::fs::write(new.work.join("why.toml"), "move = 'drop'").unwrap();
    let out = new.run(&api, &new.at, "stale");
    assert!(!out.status.success());
    let (_, err) = text(&out);
    for part in [
        "v1 a build planned; preflight, a~bug~0: fizzle: missing example; round cap, a~bug~1: Round two said fix",
        "round cap, a~bug~2: The empty lane still fails.",
        "A build counts when it runs out of review rounds. Preflight returns do not count.",
        "failed builds since the line began: 2",
        "This line stops at 2 failed builds.",
        "It is the owner's",
        "cm escalate",
        "No stop card was filed",
    ] {
        assert!(err.contains(part), "{err}");
    }
    assert!(api.writes().is_empty());
    assert_eq!(
        common::sh(&new.work, &["ls-remote", "origin", "refs/heads/main"]),
        format!("{}\trefs/heads/main", new.at)
    );
}

#[test]
fn only_replace_takes_the_three_file_arguments_and_it_needs_all_three() {
    let dir = tempfile::tempdir().unwrap();
    let api = api();
    let reject = |command: &[&str], flags: &[&str], expected: &str| {
        let args: Vec<_> = [
            &["--epoch", "demo"][..],
            command,
            &[
                "--card",
                YIELD,
                "--why-file",
                "missing",
                "--packet-sha256",
                "missing",
            ],
            flags,
        ]
        .concat();
        let out = cm(&api.url, dir.path(), &args);
        let (_, err) = text(&out);
        assert!(
            !out.status.success() && err.contains(expected),
            "{args:?}: {err}"
        );
    };
    let flags = [("--file", NEW_PATH), ("--at", "HEAD"), ("--on", "build")];
    for (flag, value) in flags {
        reject(&["escalate"], &[flag, value], "unexpected argument");
        for word in ["drop", "resume", "escalate"] {
            reject(&["decide", word], &[flag, value], "omit all three");
        }
        let rest: Vec<_> = flags
            .iter()
            .filter(|(name, _)| *name != flag)
            .flat_map(|&(name, value)| [name, value])
            .collect();
        reject(&["decide", "replace"], &rest, flag);
    }
    reject(
        &["decide", "replace"],
        &[],
        "give --file, --at and --on together",
    );
    assert!(api.requests().is_empty());
}

#[test]
fn replace_checks_publication_before_reads_then_the_why_and_packet_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let new = Replacement::new(dir.path());
    let api = api();
    common::sh(&new.work, &["commit", "--allow-empty", "-m", "local"]);
    let out = new.run(&api, "HEAD", "stale");
    assert!(
        text(&out).1.contains("is not on origin/main"),
        "{:?}",
        text(&out)
    );
    assert!(api.requests().is_empty());

    let out = new.run(&api, &new.at, "stale");
    assert!(
        text(&out).1.contains("read the packet again"),
        "{:?}",
        text(&out)
    );
    std::fs::write(new.work.join("why.toml"), "move = 'resume'").unwrap();
    let out = new.run(&api, &new.at, "stale");
    assert!(
        text(&out).1.contains("but the command takes replace"),
        "{:?}",
        text(&out)
    );
    assert!(api.writes().is_empty());
}

#[test]
fn a_refused_replace_prints_the_code_and_is_not_resent() {
    let dir = tempfile::tempdir().unwrap();
    let new = Replacement::new(dir.path());
    let api = with_refusals(
        vec![],
        (409, problem("not_listed", "replace is not listed now")),
    );
    let hash = read_hash(&api.url, &new.tokens);
    let out = new.run(&api, &new.at, &hash);
    assert!(!out.status.success());
    assert!(
        text(&out)
            .1
            .contains("refused not_listed: replace is not listed now"),
        "{:?}",
        text(&out)
    );
    assert_eq!(api.writes().len(), 1);
}

/// A packet that changed after it was read is not decided on: the why is not sent, and the
/// error names the hash read and the hash now.
#[test]
fn a_packet_changed_since_it_was_read_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "read", None);
    token(&tokens, "demo", "adjudicate", None);
    let hash = read_hash(&api().url, &tokens);
    let changed = StandIn::start(|req: &Request, _| {
        let name = req
            .path
            .strip_prefix("/v1/epochs/demo/cards/")
            .unwrap_or("");
        match (req.method.as_str(), card(name)) {
            ("GET", Some(mut view)) => {
                if name == "a" {
                    view["line"]["state"] = json!("cancelled");
                }
                (200, view.to_string())
            }
            _ => (200, WRITTEN.to_owned()),
        }
    });
    let file = dir.path().join("why.toml");
    std::fs::write(&file, "move = \"escalate\"\n").unwrap();
    let args = [
        "--epoch",
        "demo",
        "escalate",
        "--card",
        YIELD,
        "--why-file",
        file.to_str().unwrap(),
        "--packet-sha256",
        &hash,
    ];
    let out = decide(&changed.url, &tokens, dir.path(), &args);
    assert!(!out.status.success());
    let (_, err) = text(&out);
    let now = read_hash(&changed.url, &tokens);
    assert_ne!(now, hash);
    assert!(
        err.contains(&format!("the packet read was {hash}, but it is {now} now")),
        "{err}"
    );
    assert!(
        changed.requests().iter().all(|r| r.method == "GET"),
        "{:?}",
        changed.requests()
    );
}

/// A why citing a commit the checkout lacks, lines past a file's end, a file the commit lacks,
/// a repository with no checkout and a commit in no commit form is refused, each named, and
/// nothing reaches the API: not the move, and not the packet's reads.
#[test]
fn a_why_citing_what_does_not_resolve_is_refused_locally() {
    let dir = tempfile::tempdir().unwrap();
    let work = repository(dir.path(), &[("src/lib.rs", FILE)]);
    let sha = common::sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "read", None);
    token(&tokens, "demo", "adjudicate", None);
    let file = dir.path().join("why.toml");
    let missing = "0000000deadbeef0000000000000000000000000";
    let in_test = "0000000deadbeef0000000000000000000000001";
    let in_run = "0000000deadbeef0000000000000000000000002";
    std::fs::write(
        &file,
        format!(
            "move = \"drop\"\n\
             [[evidence]]\nkind = \"commit\"\nref = \"{missing}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"path\"\nref = \"src/lib.rs:4@{sha}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"test\"\nref = \"src/gone.rs:1@{sha}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"commit\"\nref = \"other/repo@{sha}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"commit\"\nref = \"HEAD\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"test\"\nref = \"o/r@{in_test}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"ci-run\"\nref = \"{in_run}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"commit\"\nref = \"sub/repo@{sha}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"path\"\nref = \"src/lib.rs:3@{sha}\"\nsays = \"resolves\"\n"
        ),
    )
    .unwrap();
    let api = api();
    let checkout = format!("o/r={}", work.display());
    let inside = format!("sub/repo={}", work.join("src").display());
    let args = [
        "--epoch",
        "demo",
        "decide",
        "--card",
        YIELD,
        "drop",
        "--why-file",
        file.to_str().unwrap(),
        "--checkout",
        &checkout,
        "--checkout",
        &inside,
        "--packet-sha256",
        "00",
    ];
    let out = decide(&api.url, &tokens, &work, &args);
    assert!(!out.status.success());
    let (_, err) = text(&out);
    assert!(err.contains("the why was not sent"), "{err}");
    for named in [
        format!("{missing:?} names no commit"),
        format!("\"src/lib.rs:4@{sha}\" names lines past the file's end at 3"),
        format!("\"src/gone.rs:1@{sha}\" names no file"),
        format!("\"other/repo@{sha}\" has no checkout"),
        "\"HEAD\" does not read: a commit is cited as".to_owned(),
        format!("\"o/r@{in_test}\" names no commit"),
        format!("{in_run:?} names no commit"),
        format!("\"sub/repo@{sha}\" has no checkout"),
        "is not a checkout's top folder".to_owned(),
    ] {
        assert!(err.contains(&named), "{named} missing from {err}");
    }
    assert!(
        !err.contains("src/lib.rs:3@"),
        "a resolving citation is not named: {err}"
    );
    assert!(api.requests().is_empty(), "{:?}", api.requests());
}

/// `escalate` adds `move = "escalate"` to a why with none and prints the filing, plain or as
/// the API's JSON; a why naming another move than the command's, or bringing its own
/// provenance, is refused before anything is sent.
#[test]
fn escalate_names_its_move_and_a_conflicting_why_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "read", None);
    token(&tokens, "demo", "adjudicate", None);
    let api = api_answering(FILED);
    let hash = read_hash(&api.url, &tokens);
    let file = dir.path().join("why.toml");
    let written = "rule = \"section 5\"\n\n[yield]\ncard = \"a~bug~1\"\n";
    std::fs::write(&file, written).unwrap();
    let args = [
        "--epoch",
        "demo",
        "escalate",
        "--card",
        YIELD,
        "--why-file",
        file.to_str().unwrap(),
        "--packet-sha256",
        &hash,
    ];
    let out = decide(&api.url, &tokens, dir.path(), &args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "opened=[a~bug~1~bug~1] receipt.bug=a~bug~1~bug~1 receipt.kind=filed repeated=false\n"
    );
    let sent = api
        .requests()
        .into_iter()
        .find(|r| r.method == "POST")
        .unwrap();
    let why = sent.json()["why"].as_str().unwrap().to_owned();
    assert!(
        why.starts_with(&format!("move = \"escalate\"\n{written}")),
        "{why}"
    );
    let doc: toml::Table = toml::from_str(&why).unwrap();
    assert_eq!(
        doc["provenance"]["packet_sha256"].as_str(),
        Some(hash.as_str())
    );
    assert_eq!(doc["provenance"]["model"].as_str(), Some("opus"));
    let json_args: Vec<&str> = ["--json"].into_iter().chain(args).collect();
    let out = decide(&api.url, &tokens, dir.path(), &json_args);
    assert_eq!(json_of(&out), serde_json::from_str::<Value>(FILED).unwrap());

    let before = api.requests().len();
    std::fs::write(
        &file,
        "move = \"resume\"\n\n[provenance]\nmodel = \"mine\"\n",
    )
    .unwrap();
    let args = [
        "--epoch",
        "demo",
        "decide",
        "--card",
        YIELD,
        "drop",
        "--why-file",
        file.to_str().unwrap(),
        "--packet-sha256",
        &hash,
    ];
    let out = decide(&api.url, &tokens, dir.path(), &args);
    assert!(!out.status.success());
    let (_, err) = text(&out);
    assert!(
        err.contains("its move is \"resume\", but the command takes drop"),
        "{err}"
    );
    assert!(err.contains("it has a provenance table"), "{err}");
    assert_eq!(api.requests().len(), before);

    std::fs::write(&file, "move = \n").unwrap();
    let out = decide(&api.url, &tokens, dir.path(), &args);
    assert!(text(&out).1.contains("it is not TOML"), "{:?}", text(&out));
    assert_eq!(api.requests().len(), before);
}

/// A refusal of the move is the API's, printed with its code; cm does not send it again.
#[test]
fn a_refused_move_is_printed_and_not_resent() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "read", None);
    token(&tokens, "demo", "adjudicate", None);
    let api = StandIn::start(|req: &Request, _| {
        let name = req
            .path
            .strip_prefix("/v1/epochs/demo/cards/")
            .unwrap_or("");
        match (req.method.as_str(), card(name)) {
            ("GET", Some(view)) => (200, view.to_string()),
            _ => (409, problem("not_listed", "drop is not listed now")),
        }
    });
    let hash = read_hash(&api.url, &tokens);
    let file = dir.path().join("why.toml");
    std::fs::write(&file, "move = \"drop\"\n").unwrap();
    let args = [
        "--epoch",
        "demo",
        "decide",
        "--card",
        YIELD,
        "drop",
        "--why-file",
        file.to_str().unwrap(),
        "--packet-sha256",
        &hash,
    ];
    let out = decide(&api.url, &tokens, dir.path(), &args);
    assert!(!out.status.success());
    assert!(
        text(&out)
            .1
            .contains("refused not_listed: drop is not listed now"),
        "{:?}",
        text(&out)
    );
    assert_eq!(
        api.requests().iter().filter(|r| r.method == "POST").count(),
        1
    );
}

/// A write that opened cards: every card in `opened` holds it, and so does its receipt's.
fn submitted(seq: u64, card: &str, submission: u32, opened: &[&str]) -> Value {
    json!({"seq": seq, "at": 90 + seq, "actor": "build", "verb": "submit",
        "event": {"verb": "submit", "card": card, "generation": 1,
            "revision": {"kind": "commit", "commit": format!("c0ffee{submission:02}")}, "adopts": []},
        "receipt": {"kind": "submitted", "card": card, "submission": submission},
        "opened": opened})
}

/// A verdict on `card` with one finding, opening `opened`.
fn verdict(seq: u64, card: &str, verdict: &str, finding: &str, opened: &[&str]) -> Value {
    let mut written = judged(
        seq,
        card,
        verdict,
        json!([{"row": "edges", "text": finding}]),
    );
    written["opened"] = json!(opened);
    written
}

fn work_view(card: &str, history: Vec<Value>) -> Value {
    let mut view = subject_view();
    view["line"]["card"] = json!(card);
    view["detail"]["role"]["file"]["reference"] = json!(format!(
        "cmrn:demo:card/{card}@0123456789abcdef0123456789abcdef01234567"
    ));
    view["history"] = json!(history);
    view
}

fn gate_on(card: &str, subject: &str, history: Vec<Value>) -> Value {
    let mut view = gate_view(card, 1, json!({}));
    view["line"]["subject"] = json!(subject);
    view["detail"]["standing"] = json!({"kind": "planned"});
    view["history"] = json!(history);
    view
}

fn bug_on(card: &str, subject: &str, history: Vec<Value>) -> Value {
    let mut view = yield_view();
    view["line"]["card"] = json!(card);
    view["line"]["subject"] = json!(subject);
    view["history"] = json!(history);
    view
}

/// A stand-in serving these views by their card, and nothing else.
fn serving(views: Vec<Value>) -> StandIn {
    StandIn::start(move |req: &Request, _| {
        let name = req
            .path
            .strip_prefix("/v1/epochs/demo/cards/")
            .unwrap_or("");
        match views.iter().find(|v| v["line"]["card"] == name) {
            Some(view) if req.method == "GET" => (200, view.to_string()),
            _ => (404, problem("no_such_card", "no such card")),
        }
    })
}

/// The packet `cm packet --card` shows for `card`, and its hash; each card read once.
fn packet_of(api: &StandIn, card: &str) -> (String, String) {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let args = ["--epoch", "demo", "--json", "packet", "--card", card];
    let read = json_of(&cm(&api.url, dir.path(), &args));
    let paths: Vec<String> = api.requests().iter().map(|r| r.path.clone()).collect();
    let mut once = paths.clone();
    once.sort();
    once.dedup();
    assert_eq!(once.len(), paths.len(), "a card read twice: {paths:?}");
    (
        read["packet"].as_str().unwrap().to_owned(),
        read["hash"].as_str().unwrap().to_owned(),
    )
}

fn holds(shown: &str, parts: &[&str]) {
    let missing: Vec<&&str> = parts.iter().filter(|p| !shown.contains(**p)).collect();
    assert!(missing.is_empty(), "{missing:?} missing from:\n{shown}");
    let findings = shown.split("## Findings").nth(1).unwrap();
    let findings = findings.split("## Revisions").next().unwrap();
    let mut events: Vec<u64> = findings
        .lines()
        .filter_map(|l| l.strip_prefix("- event "))
        .map(|l| l.split(':').next().unwrap().parse().unwrap())
        .collect();
    let written = events.clone();
    events.sort();
    events.dedup();
    assert_eq!(written, events, "each verdict once, in the order written");
}

/// A triage ask: its yield is filed on the bug card the round cap filed on the work card, so
/// the work card is two cards up. The packet holds the preflight's verdict, both rounds'
/// findings, the work card's submissions and its file.
#[test]
fn an_asks_packet_holds_the_work_card_two_up_and_every_round() {
    let created = json!({"seq": 1, "at": 1, "actor": "plan", "verb": "create",
        "opened": ["w~pre~1"]});
    let pre = verdict(2, "w~pre~1", "accept", "preflight: the card is enough", &[]);
    let one = submitted(10, "w", 1, &["w~review~1", "w~peer~1"]);
    let review_one = verdict(
        11,
        "w~review~1",
        "fix",
        "round one: no empty-lane test",
        &[],
    );
    let peer_one = verdict(12, "w~peer~1", "fix", "round one: unchecked lane name", &[]);
    let two = submitted(20, "w", 2, &["w~review~2", "w~peer~2"]);
    let review_two = verdict(
        21,
        "w~review~2",
        "fix",
        "round two: still no empty-lane test",
        &[],
    );
    let capped = verdict(
        22,
        "w~peer~2",
        "accept",
        "round two: fine by me",
        &["w~bug~1"],
    );
    let asked = json!({"seq": 30, "at": 130, "actor": "triage", "verb": "ask",
        "receipt": {"kind": "asked", "card": "w~bug~1", "bug": "w~bug~1~bug~1"},
        "opened": ["w~bug~1~bug~1"]});
    let api = serving(vec![
        bug_on("w~bug~1~bug~1", "w~bug~1", vec![asked.clone()]),
        bug_on("w~bug~1", "w", vec![capped.clone(), asked]),
        work_view("w", vec![created.clone(), one.clone(), two.clone()]),
        gate_on("w~pre~1", "w", vec![created, pre]),
        gate_on("w~review~1", "w", vec![one.clone(), review_one]),
        gate_on("w~peer~1", "w", vec![one, peer_one]),
        gate_on("w~review~2", "w", vec![two.clone(), review_two]),
        gate_on("w~peer~2", "w", vec![two, capped]),
    ]);
    let (shown, hash) = packet_of(&api, "w~bug~1~bug~1");
    assert_eq!(hash, sha256(&shown));
    holds(
        &shown,
        &[
            "## The card it is filed on",
            "## The card w~bug~1 is filed on",
            "event 2: w~pre~1 generation 1 accept",
            "round one: no empty-lane test",
            "round one: unchecked lane name",
            "round two: still no empty-lane test",
            "event 22: w~peer~2 generation 1 accept",
            r#"event 10: w generation 1: {"commit":"c0ffee01","kind":"commit"}"#,
            r#"event 20: w generation 1: {"commit":"c0ffee02","kind":"commit"}"#,
            "cmrn:demo:card/w@0123456789abcdef0123456789abcdef01234567",
        ],
    );
}

/// The views of a lane whose first stage is a check, whose accept opens two review gates,
/// over two rounds; `later` is round two's second-stage finding.
fn checked_lane(later: &str) -> Vec<Value> {
    let one = submitted(10, "c", 1, &["c~check~1"]);
    let check_one = verdict(
        11,
        "c~check~1",
        "accept",
        "check one passes",
        &["c~review~1", "c~peer~1"],
    );
    let review_one = verdict(12, "c~review~1", "fix", "round one: review finding", &[]);
    let peer_one = verdict(13, "c~peer~1", "fix", "round one: peer finding", &[]);
    let two = submitted(20, "c", 2, &["c~check~2"]);
    let check_two = verdict(
        21,
        "c~check~2",
        "accept",
        "check two passes",
        &["c~review~2", "c~peer~2"],
    );
    let review_two = verdict(22, "c~review~2", "fix", later, &[]);
    let peer_two = verdict(
        23,
        "c~peer~2",
        "fix",
        "round two: peer finding",
        &["c~bug~1"],
    );
    vec![
        bug_on("c~bug~1", "c", vec![peer_two.clone()]),
        work_view("c", vec![one.clone(), two.clone()]),
        gate_on("c~check~1", "c", vec![one, check_one.clone()]),
        gate_on("c~review~1", "c", vec![check_one.clone(), review_one]),
        gate_on("c~peer~1", "c", vec![check_one, peer_one]),
        gate_on("c~check~2", "c", vec![two, check_two.clone()]),
        gate_on("c~review~2", "c", vec![check_two.clone(), review_two]),
        gate_on("c~peer~2", "c", vec![check_two, peer_two]),
    ]
}

/// A lane whose first stage is a check: the reviews are opened by the check's accept, not by
/// the work card. The packet holds every round's findings, and a later stage's finding is
/// under the hash.
#[test]
fn a_packet_holds_the_findings_of_gates_a_check_opened() {
    let (shown, hash) = packet_of(
        &serving(checked_lane("round two: review finding")),
        "c~bug~1",
    );
    holds(
        &shown,
        &[
            "check one passes",
            "round one: review finding",
            "round one: peer finding",
            "check two passes",
            "round two: review finding",
            "round two: peer finding",
        ],
    );
    let (changed, other) = packet_of(
        &serving(checked_lane("round two: another finding")),
        "c~bug~1",
    );
    assert!(changed.contains("round two: another finding"), "{changed}");
    assert_ne!(hash, other, "a later stage's finding is under the hash");
}

/// A round two where the first reviewer's accept opens the second reviewer's gate, whose
/// accept opens the ship gate, whose verdict files the yield; round one went the same way to
/// a fix from the second reviewer. The packet holds all three of round two's verdicts and the
/// finding of round one's second reviewer, which no card but its own gate holds.
#[test]
fn a_packet_holds_the_verdicts_of_gates_a_gate_opened() {
    let one = submitted(10, "s", 1, &["s~review~1"]);
    let review_one = verdict(
        11,
        "s~review~1",
        "accept",
        "round one: review accepts",
        &["s~peer~1"],
    );
    let peer_one = verdict(12, "s~peer~1", "fix", "round one: peer finding", &[]);
    let two = submitted(20, "s", 2, &["s~review~2"]);
    let review_two = verdict(
        21,
        "s~review~2",
        "accept",
        "round two: review accepts",
        &["s~peer~2"],
    );
    let peer_two = verdict(
        22,
        "s~peer~2",
        "accept",
        "round two: peer accepts",
        &["s~ship~2"],
    );
    let ship = verdict(
        23,
        "s~ship~2",
        "fix",
        "round two: the merge was refused",
        &["s~bug~1"],
    );
    let api = serving(vec![
        bug_on("s~bug~1", "s", vec![ship.clone()]),
        work_view("s", vec![one.clone(), two.clone()]),
        gate_on("s~review~1", "s", vec![one, review_one.clone()]),
        gate_on("s~peer~1", "s", vec![review_one, peer_one]),
        gate_on("s~review~2", "s", vec![two, review_two.clone()]),
        gate_on("s~peer~2", "s", vec![review_two, peer_two.clone()]),
        gate_on("s~ship~2", "s", vec![peer_two, ship]),
    ]);
    let (shown, _) = packet_of(&api, "s~bug~1");
    holds(
        &shown,
        &[
            "event 21: s~review~2 generation 1 accept",
            "event 22: s~peer~2 generation 1 accept",
            "event 23: s~ship~2 generation 1 fix",
            "round two: the merge was refused",
            "event 12: s~peer~1 generation 1 fix",
            "round one: peer finding",
        ],
    );
}

/// A card the walk reaches that the API does not serve fails the packet, named, and so
/// nothing is decided on it.
#[test]
fn a_card_the_api_does_not_serve_fails_the_packet_named() {
    let mut views = checked_lane("round two: review finding");
    views.retain(|v| v["line"]["card"] != "c~review~1");
    let api = serving(views);
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(
        &api.url,
        dir.path(),
        &["--epoch", "demo", "packet", "--card", "c~bug~1"],
    );
    assert!(!out.status.success());
    let (plain, err) = text(&out);
    assert!(plain.is_empty(), "{plain}");
    assert!(
        err.contains(
            "the packet's card c~review~1 was not read: refused no_such_card: no such card"
        ),
        "{err}"
    );
}

#[test]
fn a_park_is_visible_behind_a_different_queue_hold() {
    let outside = json!([
        {"met":false,"live":"app","claim":"c","note":"Try later","at":1},
        {"met":false,"parked":"editor","note":"Wait for\nmaintenance","at":2}
    ]);
    let mut card = subject_view();
    card["detail"]["gave"] = json!(true);
    card["line"]["outside"] = outside.clone();
    let mut queue: Value = serde_json::from_str(&common::queue("build", &["a"])).unwrap();
    let row = &mut queue["cards"][0];
    row["outside"] = outside.clone();
    row["claimable"] = json!(false);
    row["hold"] = json!({"kind":"capped","counter":"attempts"});
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/v1/epochs/demo/cards/a" => (200, card.to_string()),
        "/v1/epochs/demo/lanes/build/queue" => (200, queue.to_string()),
        _ => (404, problem("no_path", "unexpected request")),
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let run = |args: &[&str]| {
        cm_command()
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", dir.path())
            .env("XDG_CONFIG_HOME", dir.path())
            .args(["--epoch", "demo"])
            .args(args)
            .output()
            .unwrap()
    };
    for args in [&["queue", "--lane", "build"][..], &["why", "a"]] {
        let out = run(args);
        assert!(out.status.success(), "{:?}", text(&out));
        let words = text(&out).0;
        assert!(
            words.contains("held: capped on attempts, parked by editor: Wait for maintenance"),
            "{words}"
        );
    }
    assert_eq!(
        json_of(&run(&["why", "a", "--json"]))["steps"][0]["outside"],
        outside
    );
}

#[test]
fn wait_and_park_events_round_trip_and_unknown_wait_keys_are_refused() {
    let mut page = json!({"lineage":"l-1","page":"all","entries":[
        {"seq":1,"at":1,"actor":"worker","verb":"release",
         "event":{"verb":"release","card":"a","generation":1,"reason":"",
            "until":{"released":"lib"},"note":"Run checks"},
         "receipt":{"kind":"released","card":"a"}},
        {"seq":2,"at":2,"actor":"editor","verb":"edit",
         "event":{"verb":"edit","card":"a","edits":0,"change":{"kind":"park","note":"Maintenance"}},
         "receipt":{"kind":"edited","card":"a"}},
        {"seq":3,"at":3,"actor":"editor","verb":"edit",
         "event":{"verb":"edit","card":"a","edits":1,"change":{"kind":"unpark"}},
         "receipt":{"kind":"edited","card":"a"}}
    ]});
    assert_eq!(json_of(&events(&page)), page);
    page["entries"][0]["event"]["until"]["extra"] = json!(true);
    let out = events(&page);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("$.entries[0].event.until.extra"),
        "{:?}",
        text(&out)
    );
}
