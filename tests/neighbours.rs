//! `cm card create` reads the board before it pushes or registers anything, and stops when
//! planned cards of the same lane and repository could take the new card, unless told to
//! register it alone. Against a stand-in that serves the board and each card's view, with
//! real card files in a scratch checkout.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::*;
use serde_json::{Value, json};

#[derive(Clone)]
struct Card {
    id: &'static str,
    lane: &'static str,
    state: &'static str,
    position: u64,
    submissions: u32,
    edits: u32,
    parent: Option<&'static str>,
    waits_on: Vec<(&'static str, &'static str)>,
    /// The commit its file reference pins; none for a bug card.
    commit: Option<String>,
    /// Claimed since the board was read: its view says working.
    claimed: bool,
}

fn card(id: &'static str, commit: &str, position: u64) -> Card {
    Card {
        id,
        lane: "lane-a",
        state: "planned",
        position,
        submissions: 0,
        edits: 0,
        parent: None,
        waits_on: Vec::new(),
        commit: Some(commit.to_owned()),
        claimed: false,
    }
}

fn bug(id: &'static str, position: u64) -> Card {
    Card {
        commit: None,
        ..card(id, "", position)
    }
}

fn line(c: &Card) -> Value {
    let waits: Vec<Value> = c
        .waits_on
        .iter()
        .map(|(card, lane)| json!({"card": card, "lane": lane}))
        .collect();
    let mut line =
        json!({"card": c.id, "lane": c.lane, "stale": [], "state": c.state, "waits_on": waits});
    if let Some(parent) = c.parent {
        line["parent"] = json!(parent);
    }
    line
}

fn view(c: &Card) -> Value {
    let (role, band) = match &c.commit {
        None => (json!({"kind": "bug", "why": "hand"}), "bug"),
        Some(commit) => (
            json!({"kind": "work", "file": {"reference": format!("cmrn:demo:card/{}@{commit}", c.id), "hash": "00"},
                "pin": 1, "moves": 0, "commits": [commit], "relies_on": []}),
            "work",
        ),
    };
    let state = match c.claimed {
        true => "working",
        false => c.state,
    };
    let mut seen = line(c);
    seen["state"] = json!(state);
    let standing = match state {
        "working" => {
            json!({"kind": "working", "cut": false, "generation": 1, "launch": "launch-1"})
        }
        _ => json!({"kind": "planned"}),
    };
    json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": c.edits, "generation": 1, "notes": [], "role": role,
        "seat": {"band": band, "position": c.position},
        "standing": standing, "submissions": c.submissions},
        "history": [], "line": seen, "lineage": "l-1"})
}

/// Serves `cards` on the board and by view, and creates any card.
fn api(cards: Vec<Card>) -> StandIn {
    StandIn::start(move |req, _| {
        if events_read(req) {
            let page = json!({"lineage": "l-1", "page": "all", "entries": []});
            return (200, page.to_string());
        }
        if board_read(req) {
            let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
            board["cards"] = cards.iter().map(line).collect();
            return (200, board.to_string());
        }
        let id = req.path.rsplit('/').next().unwrap();
        match req.method.as_str() {
            "GET" => match cards.iter().find(|c| c.id == id) {
                Some(c) => (200, view(c).to_string()),
                None => (404, problem("not_found", "no such card")),
            },
            _ => (
                200,
                json!({"repeated": false, "receipt": {"kind": "created", "card": id}, "opened": []})
                    .to_string(),
            ),
        }
    })
}

/// A card file: its header, then a body.
fn file(title: &str, repo: &str, more: &str) -> String {
    format!(
        "+++\ntitle = \"{title}\"\nrepo = \"{repo}\"\nclasses = [\"change\"]\n{more}+++\n\nThe work.\n"
    )
}

/// A scratch checkout on main with a bare origin, and plan and read tokens.
struct Rig {
    dir: tempfile::TempDir,
    work: PathBuf,
    tokens: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), &[("README", "cards\n")]);
        let tokens = dir.path().join("tokens");
        token(&tokens, "demo", "plan", None);
        token(&tokens, "demo", "read", None);
        Self { dir, work, tokens }
    }

    /// Commits and pushes `cards/<id>.md` holding `text`, committed `seconds` after a fixed time; its commit.
    fn add(&self, id: &str, text: &str, seconds: u64) -> String {
        let path = self.work.join(format!("cards/{id}.md"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        sh(&self.work, &["add", &format!("cards/{id}.md")]);
        let date = format!("{} +0000", 1_700_000_000 + seconds);
        let out = Command::new("git")
            .current_dir(&self.work)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_AUTHOR_DATE", &date)
            .args(["commit", "-q", "-m", &format!("add {id}")])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        sh(&self.work, &["push", "-q", "origin", "HEAD:main"]);
        sh(&self.work, &["rev-parse", "HEAD"])
    }

    /// Writes the new card's file, `cards/new.md`, uncommitted.
    fn write_new(&self, text: &str) {
        std::fs::create_dir_all(self.work.join("cards")).unwrap();
        std::fs::write(self.work.join("cards/new.md"), text).unwrap();
    }

    fn create(&self, api: &StandIn, more: &[&str]) -> Output {
        self.create_on("lane-a", api, more)
    }

    fn create_on(&self, lane: &str, api: &StandIn, more: &[&str]) -> Output {
        let file = self.work.join("cards/new.md");
        let mut args = vec![
            "--epoch",
            "demo",
            "card",
            "create",
            "--lane",
            lane,
            "--file",
            file.to_str().unwrap(),
        ];
        args.extend_from_slice(more);
        cm(&api.url, &self.tokens, &args)
    }

    fn origin_main(&self) -> String {
        sh(&self.origin(), &["rev-parse", "main"])
    }

    fn origin(&self) -> PathBuf {
        self.dir.path().join("origin.git")
    }
}

fn message(repo: &Path, commit: &str) -> String {
    sh(repo, &["log", "-1", "--format=%B", commit])
}

#[test]
fn a_planned_card_of_the_same_repository_stops_the_registration_changing_nothing() {
    let rig = Rig::new();
    let pinned = rig.add("other", &file("The other card", "o/r", ""), 1_000);
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let mut other = card("other", &pinned, 1);
    other.waits_on = vec![("third", "lane-b")];
    let api = api(vec![other]);
    let out = rig.create(&api, &[]);
    let (_, err) = text(&out);
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("other: The other card; waits on third"),
        "{err}"
    );
    assert!(err.contains("nothing was pushed"), "{err}");
    assert!(err.contains("A declared combo of <N> parts."), "{err}");
    assert!(
        err.contains(
            "cm card cancel --card <id> --dependents keep --reason \"folded into <new id>\""
        ),
        "{err}"
    );
    assert!(err.contains("--alone \"<why>\""), "{err}");
    assert!(creations(&api).is_empty());
    assert_eq!(rig.origin_main(), before);
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), before);

    // Registered from a commit main holds, the same stop.
    sh(&rig.work, &["add", "cards/new.md"]);
    let at = commit(&rig.work, &[], "the new card");
    let out = rig.create(&api, &["--at", &at]);
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("other: The other card"),
        "{:?}",
        text(&out)
    );
    assert!(creations(&api).is_empty());
}

#[test]
fn alone_registers_beside_the_neighbours_and_its_commit_carries_why() {
    let rig = Rig::new();
    let pinned = rig.add("other", &file("The other card", "o/r", ""), 1_000);
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(vec![card("other", &pinned, 1)]);
    let why = "it touches the release workflow, which the other card does not";
    let out = rig.create(&api, &["--alone", why]);
    let (_, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert!(err.contains(why), "{err}");
    let pushed = rig.origin_main();
    assert_ne!(pushed, before);
    let said = message(&rig.origin(), &pushed);
    assert_eq!(
        said,
        format!("Add cards/new.md\n\nRegistered alone beside other:\n{why}")
    );
    let created = creations(&api);
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].json()["file"]["commit"], pushed.as_str());
}

#[test]
fn alone_with_no_neighbours_changes_nothing() {
    let rig = Rig::new();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(Vec::new());
    let out = rig.create(&api, &["--alone", "no reason needed"]);
    let (_, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("no reason needed"), "{err}");
    assert_eq!(message(&rig.origin(), "main"), "Add cards/new.md");
    assert_eq!(creations(&api).len(), 1);
}

#[test]
fn a_new_card_without_a_header_is_checked_against_nothing_and_says_why() {
    let rig = Rig::new();
    let pinned = rig.add("other", &file("The other card", "o/r", ""), 1_000);
    rig.write_new("no header\n");
    let api = api(vec![card("other", &pinned, 1)]);
    let out = rig.create(&api, &[]);
    let (_, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("cards/new.md: it opens with no +++ header, so no planned card"),
        "{err}"
    );
    assert_eq!(creations(&api).len(), 1);
}

#[test]
fn an_empty_why_is_refused() {
    let rig = Rig::new();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(Vec::new());
    for why in ["", "  "] {
        let out = rig.create(&api, &["--alone", why]);
        assert!(!out.status.success(), "{why:?}");
        assert!(text(&out).1.contains("say why"), "{:?}", text(&out));
    }
    assert!(api.requests().is_empty());
}

#[test]
fn without_a_read_token_nothing_is_pushed_or_registered() {
    let rig = Rig::new();
    std::fs::remove_file(rig.tokens.join("demo/read.jwt")).unwrap();
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(Vec::new());
    let out = rig.create(&api, &[]);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("read.jwt"), "{:?}", text(&out));
    assert!(api.requests().is_empty());
    assert_eq!(rig.origin_main(), before);
}

#[test]
fn a_neighbour_whose_file_is_missing_at_its_pin_is_listed_as_repository_unknown() {
    let rig = Rig::new();
    let start = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(vec![card("lost", &start, 1)]);
    let out = rig.create(&api, &[]);
    let (_, err) = text(&out);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("lost: repository unknown"), "{err}");
    assert!(creations(&api).is_empty());
    assert_eq!(rig.origin_main(), start);
}

#[test]
fn a_card_that_card_first_passed_is_still_listed_and_the_one_it_moved_is_not() {
    let rig = Rig::new();
    let older = rig.add("passed", &file("Passed", "o/r", ""), 1_000);
    let newer = rig.add("moved", &file("Moved", "o/r", ""), 2_000);
    let newest = rig.add("later", &file("Later", "o/r", ""), 3_000);
    rig.write_new(&file("The new card", "o/r", ""));
    // `card first` swapped them: an edit counted on both, the newer one now seated first.
    let mut moved = card("moved", &newer, 1);
    let mut passed = card("passed", &older, 2);
    (moved.edits, passed.edits) = (1, 1);
    // A newer card seated behind both, in plain lane order, moves nothing ahead.
    let api = api(vec![moved, passed, card("later", &newest, 3)]);
    let out = rig.create(&api, &[]);
    let (_, err) = text(&out);
    assert!(!out.status.success(), "{err}");
    assert!(err.contains("passed: Passed"), "{err}");
    assert!(err.contains("later: Later"), "{err}");
    assert!(!err.contains("moved: Moved"), "{err}");
    assert!(creations(&api).is_empty());
}

/// Each of these boards holds a card that is no neighbour: the registration goes through.
#[test]
fn none_of_these_is_a_neighbour() {
    type Case = (&'static str, &'static str, fn(&Rig) -> Vec<Card>);
    let cases: [Case; 17] = [
        ("another repository", "", |rig| {
            vec![card(
                "x",
                &rig.add("x", &file("X", "o/other", ""), 1_000),
                1,
            )]
        }),
        ("another lane", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
            x.lane = "lane-b";
            vec![x]
        }),
        ("relied on by another card", "", |rig| {
            let x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
            let mut w = card("w", &rig.add("w", &file("W", "o/r", ""), 1_000), 1);
            w.lane = "lane-b";
            w.waits_on = vec![("x", "lane-a")];
            vec![x, w]
        }),
        ("a triage child", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
            x.parent = Some("p");
            vec![x]
        }),
        ("a takeover", "", |rig| {
            let x = file("X", "o/r", "adopt = \"card/demo/old\"\n");
            vec![card("x", &rig.add("x", &x, 1_000), 1)]
        }),
        ("seated ahead of an older card", "", |rig| {
            // `card first` moved x ahead of y, older and of another repository.
            let y = card("y", &rig.add("y", &file("Y", "o/other", ""), 1_000), 2);
            let x = card("x", &rig.add("x", &file("X", "o/r", ""), 2_000), 1);
            vec![x, y]
        }),
        ("submitted", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
            x.state = "submitted";
            let mut y = card("y", &rig.add("y", &file("Y", "o/r", ""), 1_000), 2);
            y.submissions = 1;
            vec![x, y]
        }),
        ("working", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
            x.state = "working";
            vec![x]
        }),
        ("waiting on a bug card", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 2);
            x.waits_on = vec![("x~bug~1", "lane-a")];
            vec![x, bug("x~bug~1", 1)]
        }),
        (
            "one the new card relies on",
            "relies_on = [\"cmrn:demo:card/x\"]\n",
            |rig| vec![card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1)],
        ),
        ("relied on by another card, in other case", "", |rig| {
            let x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
            let mut w = card("w", &rig.add("w", &file("W", "o/r", ""), 1_000), 1);
            w.lane = "lane-b";
            w.waits_on = vec![("X", "lane-a")];
            vec![x, w]
        }),
        (
            "one the new card relies on, in other case",
            "relies_on = [\"cmrn:DEMO:card/X@0123\"]\n",
            |rig| vec![card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1)],
        ),
        ("waiting on a bug card, in other case", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 2);
            x.waits_on = vec![("x~BUG~1", "lane-a")];
            vec![x, bug("x~BUG~1", 1)]
        }),
        ("claimed since the board was read", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
            x.claimed = true;
            vec![x]
        }),
        (
            "seated ahead of an older card whose file is missing",
            "",
            |rig| {
                // An older triage child, its file not at its pin, that `card first` passed.
                let older = rig.add("unrelated", "x\n", 1_000);
                let mut child = card("child", &older, 2);
                child.parent = Some("p");
                let x = card("x", &rig.add("x", &file("X", "o/r", ""), 2_000), 1);
                vec![x, child]
            },
        ),
        ("a credential card", "", |rig| {
            let x = file("X", "o/r", "").replace("\"change\"", "\"credential\"");
            vec![card("x", &rig.add("x", &x, 1_000), 1)]
        }),
        ("any card, beside an owner-question card", "", |rig| {
            rig.write_new(
                &file("The new card", "o/r", "").replace("\"change\"", "\"owner-question\""),
            );
            vec![card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1)]
        }),
    ];
    for (case, more, board) in cases {
        let rig = Rig::new();
        rig.write_new(&file("The new card", "o/r", more));
        let cards = board(&rig);
        let api = api(cards);
        let out = rig.create(&api, &[]);
        assert!(out.status.success(), "{case}: {:?}", text(&out));
        assert_eq!(creations(&api).len(), 1, "{case}");
        let checked = !case.contains("owner-question");
        // The card line's check reads the board once; the neighbour check, once more.
        let reads = api
            .requests()
            .into_iter()
            .filter(|r| r.path == "/v1/epochs/demo/board");
        assert_eq!(reads.count(), 1 + usize::from(checked), "{case}");
        assert_eq!(message(&rig.origin(), "main"), "Add cards/new.md", "{case}");
    }
}

/// Ids, lanes and repositories name the same thing in any ASCII case, as the API and GitHub
/// compare them.
#[test]
fn a_neighbour_is_found_whatever_the_case() {
    type Case = (&'static str, &'static str, &'static str, &'static str);
    let cases: [Case; 3] = [
        ("the lane", "LANE-A", "o/r", ""),
        ("the repository", "lane-a", "O/R", ""),
        (
            "a relied-on card of another epoch",
            "lane-a",
            "o/r",
            "relies_on = [\"cmrn:prior:card/other@0123\"]\n",
        ),
    ];
    for (case, lane, repo, more) in cases {
        let rig = Rig::new();
        let pinned = rig.add("other", &file("The other card", "o/r", ""), 1_000);
        let before = rig.origin_main();
        rig.write_new(&file("The new card", repo, more));
        let api = api(vec![card("other", &pinned, 1)]);
        let out = rig.create_on(lane, &api, &[]);
        let (_, err) = text(&out);
        assert!(!out.status.success(), "{case}: {err}");
        assert!(err.contains("other: The other card"), "{case}: {err}");
        assert!(creations(&api).is_empty(), "{case}");
        assert_eq!(rig.origin_main(), before, "{case}");
    }
}

#[test]
fn a_new_card_whose_header_cannot_be_read_is_refused_changing_nothing() {
    for broken in ["+++\ntitle = \n+++\nbody\n", "+++\ntitle = \"T\"\n"] {
        let rig = Rig::new();
        let before = rig.origin_main();
        rig.write_new(broken);
        let api = api(Vec::new());
        let out = rig.create(&api, &[]);
        let (_, err) = text(&out);
        assert!(!out.status.success(), "{broken:?}: {err}");
        assert!(err.contains("nothing was pushed or registered"), "{err}");
        assert!(api.writes().is_empty(), "{broken:?}");
        assert_eq!(rig.origin_main(), before);
    }
}
