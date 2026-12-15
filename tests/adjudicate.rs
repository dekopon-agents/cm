//! The commands an adjudicator works a decision through, against a stand-in for the API:
//! `yields`, `moves`, `packet` without a generation, `queue`, `decide` and `escalate`, and
//! the `adjudicate` token they send a move with.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::Path;
use std::process::Output;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use common::{Request, StandIn, cm, cm_command, commit, problem, repository, text, token};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const YIELD: &str = "a~bug~1";

fn yield_view() -> Value {
    json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": 0, "generation": 0, "notes": [],
        "role": {"kind": "bug", "why": "cap_rounds",
            "reason": "Round two said fix: no test covers the empty lane.",
            "filed": {"kind": "hand", "body": "ab12"}},
        "seat": {"band": "bug", "position": 1},
        "standing": {"kind": "planned"}, "submissions": 0},
        "history": [{"seq": 41, "at": 100, "actor": "cm", "verb": "file",
            "event": {"verb": "file", "filing": {"kind": "hand", "card": "a"},
                "reason": "Round two said fix"},
            "opened": [YIELD]}],
        "line": {"card": YIELD, "lane": "owner", "stale": [], "state": "planned",
            "subject": "a", "waits_on": []},
        "lineage": "l-1"})
}

fn subject_view() -> Value {
    json!({"detail": {"counters": {"asks": 0, "attempts": 1, "replaced": 0, "rounds": 2},
        "edits": 0, "generation": 1, "notes": [],
        "role": {"commits": [], "file": {"hash": "00", "reference": "cmrn:demo:card/a@0123456789abcdef0123456789abcdef01234567"},
            "kind": "work", "moves": 0, "pin": 1, "relies_on": []},
        "seat": {"band": "work", "position": 2},
        "standing": {"kind": "planned"}, "submissions": 1},
        "history": [
            {"seq": 30, "at": 90, "actor": "build", "verb": "submit",
                "event": {"verb": "submit", "card": "a", "generation": 1,
                    "revision": {"kind": "commit", "commit": "feedface00"}, "adopts": []}},
            {"seq": 35, "at": 95, "actor": "review", "verb": "verdict",
                "event": {"verb": "verdict", "card": "a~review~1", "generation": 1, "verdict": "fix",
                    "findings": [{"row": "edges", "text": "no test for the empty lane"}]}}],
        "line": {"card": "a", "lane": "build", "stale": [], "state": "planned", "waits_on": []},
        "lineage": "l-1"})
}

const WRITTEN: &str =
    r#"{"repeated":false,"receipt":{"kind":"cancelled","cards":["a"]},"opened":[]}"#;

/// The stand-in an adjudicator's commands read and write: the two card views, and a move.
fn api() -> StandIn {
    StandIn::start(|req: &Request, _| {
        let path = req.path.as_str();
        match (req.method.as_str(), path) {
            ("GET", "/v1/epochs/demo/cards/a~bug~1") => (200, yield_view().to_string()),
            ("GET", "/v1/epochs/demo/cards/a") => (200, subject_view().to_string()),
            ("POST", "/v1/epochs/demo/yields/a~bug~1/moves") => (200, WRITTEN.to_owned()),
            _ => (404, problem("unknown_card", path)),
        }
    })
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
fn an_adjudicate_token_is_bound_to_its_epoch() {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "adjudicate", None);
    let file = dir.path().join("demo/adjudicate.jwt");
    let token = std::fs::read_to_string(file).unwrap();
    let body = token.trim().split('.').nth(1).unwrap();
    let claims: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap();
    assert_eq!(claims["scope"], "adjudicate");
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
        "--scope",
        "adjudicate",
        "--lane",
        "build",
        "--for",
        "1h",
    ];
    let out = cm("http://127.0.0.1:1", dir.path(), &args);
    assert!(!out.status.success());
    assert!(
        text(&out)
            .1
            .contains("only a work token is bound to a lane")
    );
}

#[test]
fn yields_lists_the_inbox_oldest_first() {
    let listed = json!({"yields": [
        {"card": YIELD, "kind": "round_cap", "lane": "owner", "subject": "a", "opened": 41, "age": 60},
        {"card": "build~bug~2", "kind": "lane_fault", "lane": "owner", "subject_lane": "build"}]});
    let given = listed.clone();
    let api = StandIn::start(move |_, _| (200, given.to_string()));
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let out = cm(&api.url, dir.path(), &["--epoch", "demo", "yields"]);
    let (plain, _) = text(&out);
    assert_eq!(
        plain,
        "a~bug~1 round_cap (owner) on a, opened at 41, 60s ago\n\
         build~bug~2 lane_fault (owner) on lane build, its opening write no longer kept\n"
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
    assert_eq!(bearer(&requests[0])["scope"], "read");
}

#[test]
fn moves_lists_the_enabled_and_the_refused() {
    let listed = json!({"card": YIELD, "kind": "round_cap",
        "moves": [
            {"move": "drop", "step": "cancel_card", "card": "a", "dependents": "cancel",
                "writes": serde_json::from_str::<Value>(WRITTEN).unwrap()},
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

/// A yield with no claim packet: the packet is built from its view and its subject's, with
/// the bug card's text, both histories, the verdict's findings and the submission's revision,
/// and the hash is of exactly the text shown.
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
        "event 35: a~review~1 generation 1 fix",
        r#"event 30: a generation 1: {"commit":"feedface00","kind":"commit"}"#,
        "cmrn:demo:card/a@0123456789abcdef0123456789abcdef01234567",
        r#""seq":41"#,
    ] {
        assert!(shown.contains(part), "{part} missing from:\n{shown}");
    }
    let args = ["--epoch", "demo", "--json", "packet", "--card", YIELD];
    let read = json_of(&cm(&api.url, dir.path(), &args));
    assert_eq!(read["packet"], shown.as_str());
    assert_eq!(read["hash"], hash);
    assert_eq!(read["yield"], yield_view());
    assert_eq!(read["subject"], subject_view());
    let paths: Vec<String> = api.requests().iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        paths[..2],
        ["/v1/epochs/demo/cards/a~bug~1", "/v1/epochs/demo/cards/a"]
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

fn decide(url: &str, tokens: &Path, cwd: &Path, args: &[&str]) -> Output {
    cm_command()
        .current_dir(cwd)
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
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
        (claims["scope"].as_str(), claims["epoch"].as_str()),
        (Some("adjudicate"), Some("demo"))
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

    let args = ["--epoch", "demo", "--json", "packet", "--card", YIELD];
    let packet = json_of(&cm(&api.url, &tokens, &args));
    assert_eq!(
        provenance["packet_sha256"].as_str(),
        packet["hash"].as_str()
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
    std::fs::write(
        &file,
        format!(
            "move = \"drop\"\n\
             [[evidence]]\nkind = \"commit\"\nref = \"{missing}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"path\"\nref = \"src/lib.rs:4@{sha}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"test\"\nref = \"src/gone.rs:1@{sha}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"commit\"\nref = \"other/repo@{sha}\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"commit\"\nref = \"HEAD\"\nsays = \"x\"\n\
             [[evidence]]\nkind = \"path\"\nref = \"src/lib.rs:3@{sha}\"\nsays = \"resolves\"\n"
        ),
    )
    .unwrap();
    let api = api();
    let args = [
        "--epoch",
        "demo",
        "decide",
        "--card",
        YIELD,
        "drop",
        "--why-file",
        file.to_str().unwrap(),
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
    ] {
        assert!(err.contains(&named), "{named} missing from {err}");
    }
    assert!(
        !err.contains("src/lib.rs:3@"),
        "a resolving citation is not named: {err}"
    );
    assert!(api.requests().is_empty(), "{:?}", api.requests());
}

/// `escalate` adds `move = "escalate"` to a why with none; a why naming another move than
/// the command's, or bringing its own provenance, is refused before anything is sent.
#[test]
fn escalate_names_its_move_and_a_conflicting_why_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "read", None);
    token(&tokens, "demo", "adjudicate", None);
    let api = api();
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
    ];
    let out = decide(&api.url, &tokens, dir.path(), &args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "opened=[] receipt.cards=[a] receipt.kind=cancelled repeated=false\n"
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
    let api = StandIn::start(|req: &Request, _| match req.method.as_str() {
        "GET" if req.path.ends_with("/cards/a") => (200, subject_view().to_string()),
        "GET" => (200, yield_view().to_string()),
        _ => (409, problem("not_listed", "drop is not listed now")),
    });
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
