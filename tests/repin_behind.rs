//! `cm card repin --behind`: which cards it re-pins to main's text, what it prints of the
//! others, and when it exits non-zero.

#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::{Arc, Mutex};

use common::{Reply, Request, StandIn, cm_command, commit, problem, repository, sh, text, token};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

struct Card {
    state: &'static str,
    commit: String,
    hash: String,
}

/// The API's cards by `<epoch>:<card>`. A re-pin from the commit a card is pinned at moves it.
type Cards = Arc<Mutex<BTreeMap<String, Card>>>;

struct Scene {
    dir: tempfile::TempDir,
    work: PathBuf,
    /// The commit every card is pinned at to begin with.
    old: String,
    cards: Cards,
}

fn hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// A ledger holding `cards`, each `<epoch>:<card>` and its state, registered at its one commit.
fn scene(cards: &[(&str, &'static str)]) -> Scene {
    let dir = tempfile::tempdir().unwrap();
    let files: Vec<(String, String)> = cards
        .iter()
        .map(|(card, _)| (path(card), format!("{card} as registered\n")))
        .collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(p, t)| (&**p, &**t)).collect();
    let work = repository(dir.path(), &files);
    let old = sh(&work, &["rev-parse", "HEAD"]);
    let held = cards.iter().map(|(card, state)| {
        let pin = Card {
            state,
            commit: old.clone(),
            hash: hash(&format!("{card} as registered\n")),
        };
        ((*card).to_owned(), pin)
    });
    let cards = Arc::new(Mutex::new(held.collect()));
    for scope in ["read", "plan"] {
        token(&dir.path().join("tokens"), "demo", scope, None);
    }
    Scene {
        dir,
        work,
        old,
        cards,
    }
}

fn path(card: &str) -> String {
    format!("ledger/cards/{}.md", card.replace(':', "/"))
}

fn line(card: &str, state: &str) -> Value {
    json!({"card": card, "lane": "build", "state": state, "stale": [], "waits_on": []})
}

/// The API over `cards`: an epoch with no card in it is unknown.
fn answer(cards: &Cards, req: &Request) -> (u16, String) {
    let mut cards = cards.lock().unwrap();
    let at: Vec<&str> = req.path.split('/').collect();
    let epoch = at[3];
    if at[4] == "board" {
        let prefix = format!("{epoch}:");
        let mut lines: Vec<Value> = cards
            .iter()
            .filter_map(|(name, card)| Some(line(name.strip_prefix(&prefix)?, card.state)))
            .collect();
        if lines.is_empty() {
            return (404, problem("no_such_epoch", "no such epoch"));
        }
        // A gate card has no file: it is never read.
        let mut gate = line("moved~pre~1", "planned");
        gate["subject"] = json!("moved");
        lines.push(gate);
        let mut board: Value = serde_json::from_str(&common::empty_board()).unwrap();
        board["cards"] = json!(lines);
        return (200, board.to_string());
    }
    let id = at[5];
    let card = cards.get_mut(&format!("{epoch}:{id}")).unwrap();
    if req.method == "GET" {
        let view = json!({
            "detail": {
                "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
                "edits": 3, "generation": 0, "notes": [],
                "role": {"kind": "work", "commits": [], "moves": 0, "pin": 1, "relies_on": [],
                    "file": {"hash": card.hash,
                        "reference": format!("cmrn:{epoch}:card/{id}@{}", card.commit)}},
                "seat": {"band": "work", "position": 1}, "standing": {"kind": "planned"},
                "submissions": 0
            },
            "history": [], "lineage": "l-1", "line": line(id, card.state)
        });
        return (200, view.to_string());
    }
    let body = req.json();
    assert_eq!(body["from"], card.commit.as_str());
    card.commit = body["file"]["commit"].as_str().unwrap().to_owned();
    card.hash = body["file"]["hash"].as_str().unwrap().to_owned();
    let receipt = json!({"kind": "repinned", "card": id, "pin": "2"});
    let written = json!({"repeated": false, "receipt": receipt, "opened": []});
    (200, written.to_string())
}

impl Scene {
    fn api(&self) -> StandIn {
        self.api_but(|_| None)
    }

    /// The API, with `other`'s reply to the requests it takes.
    fn api_but(
        &self,
        other: impl Fn(&Request) -> Option<Reply<String>> + Send + 'static,
    ) -> StandIn {
        let cards = self.cards.clone();
        StandIn::start_with(move |req, _| other(req).unwrap_or_else(|| answer(&cards, req).into()))
    }

    /// Main with `<card> as corrected` in each of these cards' files.
    fn corrected(&self, cards: &[&str]) -> String {
        for card in cards {
            std::fs::write(self.work.join(path(card)), format!("{card} as corrected\n")).unwrap();
        }
        commit(&self.work, &[], "correct")
    }

    fn command(&self, url: &str) -> std::process::Command {
        let mut command = cm_command();
        command
            .current_dir(&self.work)
            .env("CM_API", url)
            .env("CM_TOKEN_DIR", self.dir.path().join("tokens"))
            .env_remove("CM_CARDS_DIR")
            .args(["--epoch", "demo", "card", "repin"]);
        command
    }

    fn sweep(&self, api: &StandIn, more: &[&str]) -> Output {
        self.command(&api.url)
            .args(["--behind", "--cards", "ledger/cards"])
            .args(more)
            .output()
            .unwrap()
    }
}

fn repinned(card: &str, old: &str, new: &str) -> String {
    format!("repinned {card} {old} -> {new} (changed at {new})\n")
}

#[test]
fn a_single_repin_refuses_sweep_options_before_any_request() {
    let scene = scene(&[("demo:one", "planned")]);
    scene.corrected(&["demo:one"]);
    let api = scene.api();
    let single: &[&str] = &[
        "--card",
        "one",
        "--file",
        "ledger/cards/demo/one.md",
        "--at",
        "HEAD",
        "--reason",
        "correction",
    ];
    let usage = "cm card repin --behind [--cards <FOLDER>] [--dry-run]";
    for sweep in [
        &["--dry-run"][..],
        &["--cards", "ledger/cards"],
        &["--cards", "ledger/cards", "--dry-run"],
    ] {
        for args in [[single, sweep].concat(), [sweep, single].concat()] {
            let out = scene.command(&api.url).args(&args).output().unwrap();
            let err = text(&out).1;
            assert_eq!(out.status.code(), Some(2), "{args:?} {:?}", text(&out));
            assert!(err.contains(usage), "{args:?} {err}");
            assert!(api.requests().is_empty(), "{args:?}");
        }
    }
    let help = scene.command(&api.url).arg("--help").output().unwrap();
    assert!(help.status.success() && text(&help).0.contains(usage));
}

#[test]
fn only_the_planned_card_whose_file_moved_is_repinned_and_only_once() {
    let scene = scene(&[
        ("demo:cancelled", "cancelled"),
        ("demo:moved", "planned"),
        ("demo:same", "planned"),
        ("demo:working", "working"),
    ]);
    let changed = scene.corrected(&["demo:cancelled", "demo:moved", "demo:working"]);
    // Main's tip, where the card is pinned, is past the commit that changed its file.
    let tip = commit(&scene.work, &[("other.md", "other\n")], "other");
    let api = scene.api();
    let working = "demo:working: file moved on main while working; re-pinned when planned again\n";

    let out = scene.sweep(&api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    let old = &scene.old;
    assert_eq!(
        text(&out).0,
        format!("repinned demo:moved {old} -> {tip} (changed at {changed})\n{working}")
    );
    let writes = api.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].path, "/v1/epochs/demo/cards/moved/repin");
    let corrected = "demo:moved as corrected\n";
    assert_eq!(
        writes[0].json(),
        json!({"from": old, "reason": format!("its file changed on main at {changed}"),
            "file": {"commit": tip, "path": "ledger/cards/demo/moved.md",
                "hash": hash(corrected), "text": corrected}})
    );
    let reads: Vec<String> = api.requests().into_iter().map(|r| r.path).collect();
    assert!(
        !reads
            .iter()
            .any(|p| p.contains("cancelled") || p.contains('~')),
        "{reads:?}"
    );

    let out = scene.sweep(&api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(text(&out).0, working);
    assert_eq!(api.writes().len(), 1, "the second run wrote");
}

#[test]
fn a_refused_repin_is_printed_and_the_sweep_goes_on() {
    let scene = scene(&[("demo:a", "planned"), ("demo:b", "planned")]);
    let new = scene.corrected(&["demo:a", "demo:b"]);
    let api = scene.api_but(|req| {
        let refused = req.method == "POST" && req.path.contains("/a/");
        refused.then(|| Reply::Answer(409, problem("not_planned", "the card moved")))
    });
    let out = scene.sweep(&api, &["--reason", "the acceptance was wrong"]);
    assert!(!out.status.success());
    let (stdout, stderr) = text(&out);
    assert_eq!(
        stdout,
        format!(
            "demo:a: not re-pinned: refused not_planned: the card moved\n{}",
            repinned("demo:b", &scene.old, &new)
        )
    );
    assert!(stderr.contains("refused 1 of the re-pins"), "{stderr}");
    assert!(stderr.contains("demo:a"), "{stderr}");
    let writes = api.writes();
    assert_eq!(writes.len(), 2);
    for write in writes {
        assert_eq!(write.json()["reason"], "the acceptance was wrong");
    }
}

#[test]
fn a_dry_run_prints_the_same_lines_and_sends_nothing() {
    let scene = scene(&[
        ("demo:a", "planned"),
        ("demo:b", "working"),
        ("demo:c", "planned"),
        ("demo:d", "planned"),
    ]);
    std::fs::remove_file(scene.work.join(path("demo:c"))).unwrap();
    let new = scene.corrected(&["demo:a", "demo:b", "demo:d"]);
    let api = scene.api();
    let dry = scene.sweep(&api, &["--dry-run"]);
    assert!(dry.status.success(), "{:?}", text(&dry));
    assert!(api.writes().is_empty());
    let json = scene.sweep(&api, &["--dry-run", "--json"]);
    let json: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(json["dry_run"], true);
    assert_eq!(json["tip"], new.as_str());
    assert_eq!(
        json["found"][0],
        json!({"outcome": "repinned", "card": "demo:a", "from": scene.old, "to": new,
            "changed": new})
    );
    assert_eq!(json["found"].as_array().unwrap().len(), 4);
    assert!(api.writes().is_empty());

    let wet = scene.sweep(&api, &[]);
    assert!(wet.status.success(), "{:?}", text(&wet));
    assert_eq!(text(&dry).0, text(&wet).0);
    assert_eq!(api.writes().len(), 2);
}

/// The folders are main's, not the checkout's, and one epoch's tokens serve them all.
#[test]
fn every_epoch_folder_main_holds_is_swept() {
    let scene = scene(&[
        ("demo:gone", "planned"),
        ("demo:kept", "planned"),
        ("demo:sent", "submitted"),
        ("later:new", "planned"),
    ]);
    std::fs::remove_file(scene.work.join(path("demo:gone"))).unwrap();
    std::fs::create_dir(scene.work.join("ledger/cards/nowhere")).unwrap();
    std::fs::write(scene.work.join(path("nowhere:x")), "x\n").unwrap();
    let new = scene.corrected(&["demo:sent", "later:new"]);
    std::fs::remove_dir_all(scene.work.join("ledger/cards/later")).unwrap();
    let api = scene.api();
    let out = scene.sweep(&api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        format!(
            "demo:gone: file gone from main\n\
             demo:sent: file moved on main while submitted; re-pinned when planned again\n\
             {}nowhere: the API knows no such epoch\n",
            repinned("later:new", &scene.old, &new)
        )
    );
    assert_eq!(api.writes().len(), 1);
}

/// A card re-pinned by hand after the sweep's fetch is not moved back to the older text.
#[test]
fn a_card_pinned_past_the_fetched_main_is_left_alone() {
    let scene = scene(&[("demo:absent", "planned"), ("demo:ahead", "planned")]);
    let ahead = {
        sh(
            &scene.work,
            &["commit", "-q", "--allow-empty", "-m", "ahead"],
        );
        sh(&scene.work, &["rev-parse", "HEAD"])
    };
    let absent = "0123456789abcdef0123456789abcdef01234567";
    for (card, commit) in [("demo:absent", absent), ("demo:ahead", &ahead)] {
        let mut cards = scene.cards.lock().unwrap();
        let card = cards.get_mut(card).unwrap();
        card.commit = commit.to_owned();
        card.hash = hash("newer\n");
    }
    let api = scene.api();
    let out = scene.sweep(&api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    let left = "which main did not hold when fetched; left alone";
    assert_eq!(
        text(&out).0,
        format!("demo:absent: pinned at {absent}, {left}\ndemo:ahead: pinned at {ahead}, {left}\n")
    );
    assert!(api.writes().is_empty());
}

#[test]
fn a_failed_read_of_the_api_or_a_lost_repin_stops_the_sweep() {
    let scene = scene(&[("demo:a", "planned"), ("demo:b", "planned")]);
    let new = scene.corrected(&["demo:a", "demo:b"]);
    let failed = || Some(Reply::Answer(500, problem("store", "it broke")));

    let api = scene.api_but(move |req| req.path.contains("/board").then(failed)?);
    let out = scene.sweep(&api, &[]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("epoch demo can't be read"),
        "{:?}",
        text(&out)
    );
    assert!(api.writes().is_empty());

    let lost = |req: &Request| req.method == "POST" && req.path.contains("/b/");
    let api = scene.api_but(move |req| lost(req).then_some(Reply::Disconnect));
    let out = scene.sweep(&api, &[]);
    assert!(!out.status.success());
    let (stdout, stderr) = text(&out);
    assert_eq!(stdout, repinned("demo:a", &scene.old, &new), "{stderr}");
    assert!(
        stderr.contains("stopped at demo:b, which may have been re-pinned; run it again"),
        "{stderr}"
    );

    // Card a is at main's text now, and b's view fails.
    let read = |req: &Request| req.method == "GET" && req.path.ends_with("/b");
    let api = scene.api_but(move |req| read(req).then(failed)?);
    let out = scene.sweep(&api, &[]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("demo:b can't be read"),
        "{:?}",
        text(&out)
    );
    assert!(api.writes().is_empty());
}

/// A file Git cannot read is a failure, never a file that is gone.
#[test]
fn a_failed_read_of_main_stops_the_sweep() {
    let scene = scene(&[("demo:a", "planned")]);
    scene.corrected(&["demo:a"]);
    let blob = sh(&scene.work, &["rev-parse", "HEAD:ledger/cards/demo/a.md"]);
    let (folder, name) = blob.split_at(2);
    std::fs::remove_file(scene.work.join(".git/objects").join(folder).join(name)).unwrap();
    let api = scene.api();
    let out = scene.sweep(&api, &[]);
    assert!(!out.status.success());
    let (stdout, stderr) = text(&out);
    assert_eq!(stdout, "");
    assert!(stderr.contains("git -C"), "{stderr}");
    assert!(!stderr.contains("holds no file"), "{stderr}");
    assert!(api.writes().is_empty());

    std::fs::remove_dir_all(scene.dir.path().join("origin.git")).unwrap();
    let out = scene.sweep(&api, &[]);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("fetch"), "{:?}", text(&out));
    assert!(api.writes().is_empty());
}

#[test]
fn the_cards_folder_is_the_option_or_the_environment_and_must_hold_epochs() {
    let scene = scene(&[("demo:a", "planned")]);
    let new = scene.corrected(&["demo:a"]);
    let api = scene.api();
    let run = |folder: Option<&str>, args: &[&str]| {
        let mut command = scene.command(&api.url);
        command.arg("--behind").args(args);
        if let Some(folder) = folder {
            command.env("CM_CARDS_DIR", folder);
        }
        command.output().unwrap()
    };
    let main: &Path = &scene.work;
    std::fs::create_dir(main.join("empty")).unwrap();
    for (folder, args, wanted) in [
        (None, &[][..], "give --cards <folder> or set CM_CARDS_DIR"),
        (
            Some("ledger/cards"),
            &["--cards", "empty"],
            "holds no epoch folder in empty",
        ),
        (
            Some("ledger/cards"),
            &["--card", "a"],
            "cannot be used with",
        ),
        (
            Some("ledger/cards"),
            &["--reason", " "],
            "Add --reason \"…\"",
        ),
    ] {
        let out = run(folder, args);
        assert!(!out.status.success(), "{args:?}");
        assert!(text(&out).1.contains(wanted), "{args:?}: {:?}", text(&out));
    }
    assert!(api.requests().is_empty());

    let out = run(Some("ledger/cards"), &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(text(&out).0, repinned("demo:a", &scene.old, &new));
}
