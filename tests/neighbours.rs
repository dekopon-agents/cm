//! `cm card create` reads every board the card line's check reads before it pushes or
//! registers anything. It lists every live work card of the new card's repository, and stops
//! while a planned, never-submitted one off the `owner` and `mac` lanes is unanswered. Against a
//! stand-in that serves two epochs' boards and each card's view, with real card files in a
//! scratch checkout holding both epochs' card folders.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::*;
use serde_json::{Value, json};

#[derive(Clone)]
struct Card {
    epoch: &'static str,
    id: &'static str,
    lane: &'static str,
    state: &'static str,
    position: u64,
    submissions: u32,
    edits: u32,
    parent: Option<&'static str>,
    /// A gate or bug card's subject, as the board shows it.
    subject: Option<&'static str>,
    waits_on: Vec<(&'static str, &'static str)>,
    /// The epoch and card of each card its view says it relies on.
    relies_on: Vec<(&'static str, &'static str)>,
    /// The commit its file reference pins; none for a gate or bug card.
    commit: Option<String>,
    /// Claimed since the board was read: its view says working.
    claimed: bool,
}

fn card(id: &'static str, commit: &str, position: u64) -> Card {
    Card {
        epoch: "demo",
        id,
        lane: "lane-a",
        state: "planned",
        position,
        submissions: 0,
        edits: 0,
        parent: None,
        subject: None,
        waits_on: Vec::new(),
        relies_on: Vec::new(),
        commit: Some(commit.to_owned()),
        claimed: false,
    }
}

/// A card with no file: a bug card, its subject on the board when its id is `<card>~bug~N`.
fn bug(id: &'static str, position: u64) -> Card {
    Card {
        commit: None,
        subject: id.rsplit_once("~bug~").map(|(subject, _)| subject),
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
    if let Some(subject) = c.subject {
        line["subject"] = json!(subject);
    }
    line
}

fn view(c: &Card) -> Value {
    let (role, band) = match &c.commit {
        None => (json!({"kind": "bug", "why": "hand"}), "bug"),
        Some(commit) => (
            json!({"kind": "work", "file": {"reference": format!("cmrn:{}:card/{}@{commit}", c.epoch, c.id), "hash": "00"},
                "pin": 1, "moves": 0, "commits": [commit],
                "relies_on": c.relies_on.iter().map(|(epoch, card)| json!({
                    "reference": format!("cmrn:{epoch}:card/{card}@{commit}"), "hash": "00"})).collect::<Vec<Value>>()}),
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
        "submitted" => json!({"kind": "submitted", "stage": 0, "submission": {"adopts": []}}),
        "shipped" => json!({"kind": "done", "submission": {"adopts": []}}),
        "cancelled" => json!({"kind": "cancelled"}),
        _ => json!({"kind": "planned"}),
    };
    json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": c.edits, "generation": 1, "notes": [], "role": role,
        "seat": {"band": band, "position": c.position},
        "standing": standing, "submissions": c.submissions},
        "history": [], "line": seen, "lineage": "l-1"})
}

/// Serves `cards` on their epochs' boards and by view, and creates any card. `demo` and each
/// card's epoch are epochs; any other is unknown, but each of `shut` is one it won't read.
fn api_with(cards: Vec<Card>, shut: &'static [&'static str]) -> StandIn {
    StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap().to_owned();
        let parts: Vec<&str> = path.trim_start_matches("/v1/epochs/").split('/').collect();
        let epoch = parts[0];
        if shut.contains(&epoch) {
            return (409, problem("epoch_closed", "the epoch is closed"));
        }
        if epoch != "demo" && !cards.iter().any(|c| c.epoch == epoch) {
            return (404, problem("no_such_epoch", "no such epoch"));
        }
        let mine = cards.iter().filter(|c| c.epoch == epoch);
        if events_read(req) {
            let page = json!({"lineage": "l-1", "page": "all", "entries": []});
            return (200, page.to_string());
        }
        if board_read(req) {
            let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
            board["cards"] = mine.map(line).collect();
            return (200, board.to_string());
        }
        let id = parts.last().unwrap().to_owned();
        match req.method.as_str() {
            "GET" => match cards.iter().find(|c| c.epoch == epoch && c.id == id) {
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

fn api(cards: Vec<Card>) -> StandIn {
    api_with(cards, &[])
}

/// A card file: its header, then a body.
fn file(title: &str, repo: &str, more: &str) -> String {
    format!(
        "+++\ntitle = \"{title}\"\nrepo = \"{repo}\"\nclasses = [\"change\"]\n{more}+++\n\nThe work.\n"
    )
}

/// A scratch checkout on main with a bare origin, and plan and read tokens for `demo`. Card
/// files are in `cards/<epoch>/`.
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

    /// Commits and pushes `cards/demo/<id>.md` holding `text`, committed `seconds` after a
    /// fixed time; its commit.
    fn add(&self, id: &str, text: &str, seconds: u64) -> String {
        self.add_in("demo", id, text, seconds)
    }

    /// As `add`, in `cards/<epoch>/`.
    fn add_in(&self, epoch: &str, id: &str, text: &str, seconds: u64) -> String {
        let name = format!("cards/{epoch}/{id}.md");
        let path = self.work.join(&name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        sh(&self.work, &["add", &name]);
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

    /// Writes the new card's file, `cards/demo/new.md`, uncommitted.
    fn write_new(&self, text: &str) {
        std::fs::create_dir_all(self.work.join("cards/demo")).unwrap();
        std::fs::write(self.work.join("cards/demo/new.md"), text).unwrap();
    }

    fn create(&self, api: &StandIn, more: &[&str]) -> Output {
        self.create_on("lane-a", api, more)
    }

    fn create_on(&self, lane: &str, api: &StandIn, more: &[&str]) -> Output {
        let file = self.work.join("cards/demo/new.md");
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

/// The refusal's stderr, once it is checked that nothing was pushed or registered.
fn refused(rig: &Rig, api: &StandIn, before: &str, out: &Output) -> String {
    let (_, err) = text(out);
    assert!(!out.status.success(), "{err}");
    assert!(creations(api).is_empty(), "{err}");
    assert_eq!(rig.origin_main(), before);
    err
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
    let err = refused(&rig, &api, &before, &out);
    assert!(
        err.contains(
            "To answer, planned and never submitted:\n  other: The other card; waits on third"
        ),
        "{err}"
    );
    assert!(err.contains("Unanswered: other"), "{err}");
    assert!(err.contains("nothing was pushed"), "{err}");
    assert!(err.contains("A declared combo of <N> parts."), "{err}");
    assert!(
        err.contains(
            "cm card cancel --card <id> --dependents keep --reason \"folded into <new id>\""
        ),
        "{err}"
    );
    assert!(err.contains("--alone <id>=\"<why>\""), "{err}");
    assert!(err.contains("--alone <id>,<id>=\"<why>\""), "{err}");
    assert_eq!(sh(&rig.work, &["rev-parse", "HEAD"]), before);

    // Registered from a commit main holds, the same stop.
    sh(&rig.work, &["add", "cards/demo/new.md"]);
    let at = commit(&rig.work, &[], "the new card");
    let out = rig.create(&api, &["--at", &at]);
    let err = refused(&rig, &api, &at, &out);
    assert!(err.contains("other: The other card"), "{err}");
}

#[test]
fn alone_registers_beside_the_neighbours_and_its_commit_carries_why() {
    let rig = Rig::new();
    let pinned = rig.add("other", &file("The other card", "o/r", ""), 1_000);
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(vec![card("other", &pinned, 1)]);
    let why = "it touches the release workflow, which the other card does not";
    let out = rig.create(&api, &["--alone", &format!("other={why}")]);
    let (_, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert!(err.contains(why), "{err}");
    let pushed = rig.origin_main();
    assert_ne!(pushed, before);
    let said = message(&rig.origin(), &pushed);
    assert_eq!(
        said,
        format!(
            "Add cards/demo/new.md\n\nRegistered beside these planned cards:\nother: alone: {why}"
        )
    );
    let created = creations(&api);
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].json()["file"]["commit"], pushed.as_str());
}

#[test]
fn an_alone_without_an_id_or_naming_no_card_to_answer_is_refused() {
    let rig = Rig::new();
    let pinned = rig.add("other", &file("The other card", "o/r", ""), 1_000);
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    // The first form, a why with no id, is refused before anything is read.
    for bare in ["a reason", "=a reason", "two words=a reason"] {
        let api = api(vec![card("other", &pinned, 1)]);
        let out = rig.create(&api, &["--alone", bare]);
        let (_, err) = text(&out);
        assert!(!out.status.success(), "{bare}: {err}");
        assert!(
            err.contains("name each card it goes alone beside: --alone <id>=\"<why>\""),
            "{bare}: {err}"
        );
        assert!(api.requests().is_empty(), "{bare}");
    }
    // An id that is no card to answer is refused, beside a card to answer or none, and so is
    // a card shown for information.
    let mut working = card("busy", &pinned, 2);
    working.state = "working";
    for (case, cards, more) in [
        ("beside one", vec![card("other", &pinned, 1)], "other=fine"),
        ("beside none", Vec::new(), "other=fine"),
        ("a working card", vec![working], "busy=fine"),
    ] {
        let api = api(cards);
        let out = rig.create(&api, &["--alone", "unknown=why", "--alone", more]);
        let err = refused(&rig, &api, &before, &out);
        assert!(
            err.contains("--alone names unknown, which is not a planned, never-submitted card"),
            "{case}: {err}"
        );
        if case == "a working card" {
            assert!(err.contains("--alone names busy, which is not"), "{err}");
        }
    }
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
        err.contains("cards/demo/new.md: it opens with no +++ header, so no card beside it"),
        "{err}"
    );
    assert_eq!(creations(&api).len(), 1);
}

#[test]
fn an_empty_why_is_refused() {
    let rig = Rig::new();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(Vec::new());
    for why in ["x=", "x,y=  "] {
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
    // One to answer, and one shown: each in the group its state puts it in.
    let mut busy = card("busy", &start, 2);
    busy.state = "working";
    let api = api(vec![card("lost", &start, 1), busy]);
    let out = rig.create(&api, &[]);
    let err = refused(&rig, &api, &start, &out);
    assert!(
        err.contains("To answer, planned and never submitted:\n  lost: repository unknown"),
        "{err}"
    );
    assert!(
        err.contains("For information, nothing to answer:\n  busy (working, on lane lane-a): repository unknown"),
        "{err}"
    );
}

#[test]
fn a_card_that_card_first_moved_is_marked_and_the_others_are_listed() {
    let rig = Rig::new();
    let older = rig.add("passed", &file("Passed", "o/r", ""), 1_000);
    let newer = rig.add("moved", &file("Moved", "o/r", ""), 2_000);
    let newest = rig.add("later", &file("Later", "o/r", ""), 3_000);
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    // `card first` swapped them: an edit counted on both, the newer one now seated first.
    let mut moved = card("moved", &newer, 1);
    let mut passed = card("passed", &older, 2);
    (moved.edits, passed.edits) = (1, 1);
    // A newer card seated behind both, in plain lane order, moves nothing ahead.
    let api = api(vec![moved, passed, card("later", &newest, 3)]);
    let out = rig.create(&api, &[]);
    let err = refused(&rig, &api, &before, &out);
    assert!(err.contains("  passed: Passed"), "{err}");
    assert!(err.contains("  later: Later"), "{err}");
    assert!(
        err.contains("  moved (moved ahead by card first): Moved"),
        "{err}"
    );
}

/// Every kind of planned, never-submitted card the narrower check left out, each in the same
/// repository: the board for `rig`, and what each one is marked with.
fn every_kind(rig: &Rig) -> (Vec<Card>, Vec<(&'static str, &'static str)>) {
    let plain = |id: &'static str, title: &str, seconds| {
        card(id, &rig.add(id, &file(title, "o/r", ""), seconds), 1)
    };
    let mut lane = plain("lane", "Lane", 1_000);
    lane.lane = "lane-b";
    let mut far = card(
        "far",
        &rig.add_in("prior", "far", &file("Far", "o/r", ""), 1_000),
        1,
    );
    far.epoch = "prior";
    let mut sits = plain("sits", "Sits", 1_000);
    sits.position = 3;
    sits.waits_on = vec![("sits~bug~1", "lane-a")];
    let sits_bug = bug("sits~bug~1", 1);
    let mut child = plain("child", "Child", 1_000);
    child.position = 4;
    child.parent = Some("p");
    let takeover = card(
        "takeover",
        &rig.add(
            "takeover",
            &file("Takeover", "o/r", "adopt = \"card/demo/old\"\n"),
            1_000,
        ),
        5,
    );
    // `card first` seated `ahead` before `behind`, an older card.
    let mut behind = plain("behind", "Behind", 500);
    behind.position = 2;
    let ahead = plain("ahead", "Ahead", 2_000);
    let mut relied = plain("relied", "Relied", 1_000);
    relied.position = 6;
    // It waits on `relied`, and is of another repository.
    let mut waiter = card(
        "waiter",
        &rig.add("waiter", &file("Waiter", "o/other", ""), 1_000),
        1,
    );
    waiter.lane = "lane-b";
    waiter.waits_on = vec![("relied", "lane-a")];
    waiter.relies_on = vec![("demo", "relied")];
    let cards = vec![
        lane, far, sits, sits_bug, child, takeover, behind, ahead, relied, waiter,
    ];
    let marks = vec![
        ("lane", "lane (on lane lane-b): Lane"),
        ("prior:far", "prior:far (in epoch prior): Far"),
        (
            "sits",
            "sits (waits on a bug card (it sits)): Sits; waits on sits~bug~1",
        ),
        ("child", "child (a triage child of p): Child"),
        ("takeover", "takeover (a takeover): Takeover"),
        ("behind", "behind: Behind"),
        ("ahead", "ahead (moved ahead by card first): Ahead"),
        ("relied", "relied (relied on by waiter): Relied"),
    ];
    (cards, marks)
}

#[test]
fn every_planned_card_of_the_repository_is_listed_to_answer_with_its_mark() {
    let rig = Rig::new();
    let (cards, marks) = every_kind(&rig);
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(cards);
    let out = rig.create(&api, &[]);
    let err = refused(&rig, &api, &before, &out);
    for (_, mark) in &marks {
        assert!(err.contains(&format!("\n  {mark}\n")), "{mark}: {err}");
    }
    // Neither the bug card nor the card of another repository is listed.
    assert!(!err.contains("  sits~bug~1"), "{err}");
    assert!(!err.contains("  waiter"), "{err}");
    assert!(!err.contains("For information"), "{err}");
    let names: Vec<&str> = marks.iter().map(|(name, _)| *name).collect();
    assert!(
        err.contains(&format!("Unanswered: {}", sorted_as_listed(&err, &names))),
        "{err}"
    );

    // One left unanswered: refused, naming it alone.
    let all_but_child: Vec<&str> = names.iter().copied().filter(|n| *n != "child").collect();
    let given = format!("{}=each has its own scope", all_but_child.join(","));
    let out = rig.create(&api, &["--alone", &given]);
    let err = refused(&rig, &api, &before, &out);
    assert!(err.contains("Unanswered: child\n"), "{err}");
    assert!(
        err.contains("answered: alone: each has its own scope"),
        "{err}"
    );
}

/// `names` in the order they appear in `err`, joined as the refusal joins them.
fn sorted_as_listed(err: &str, names: &[&str]) -> String {
    let mut found: Vec<(usize, &str)> = names
        .iter()
        .map(|n| (err.find(&format!("\n  {n}")).unwrap(), *n))
        .collect();
    found.sort();
    let names: Vec<&str> = found.into_iter().map(|(_, n)| n).collect();
    names.join(", ")
}

#[test]
fn an_alone_for_each_card_or_one_naming_several_registers_and_the_commit_lists_each_answer() {
    for together in [false, true] {
        let rig = Rig::new();
        let (cards, marks) = every_kind(&rig);
        rig.write_new(&file("The new card", "o/r", ""));
        let api = api(cards);
        let mut args: Vec<String> = Vec::new();
        match together {
            false => {
                for (name, _) in &marks {
                    args.extend(["--alone".to_owned(), format!("{name}=why {name}")]);
                }
            }
            true => {
                let names: Vec<&str> = marks.iter().map(|(name, _)| *name).collect();
                args.extend(["--alone".to_owned(), format!("{}=one why", names.join(","))]);
            }
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = rig.create(&api, &args);
        let (_, err) = text(&out);
        assert!(out.status.success(), "{err}");
        assert_eq!(creations(&api).len(), 1);
        let said = message(&rig.origin(), "main");
        assert!(
            said.starts_with("Add cards/demo/new.md\n\nRegistered beside these planned cards:\n"),
            "{said}"
        );
        for (name, _) in &marks {
            let why = match together {
                false => format!("why {name}"),
                true => "one why".to_owned(),
            };
            assert!(
                said.contains(&format!("\n{name}: alone: {why}\n"))
                    || said.ends_with(&format!("\n{name}: alone: {why}")),
                "{name}: {said}"
            );
        }
        assert!(!said.contains("Live beside it"), "{said}");
    }
}

#[test]
fn a_card_the_new_card_relies_on_is_answered_by_its_header() {
    for relies in [
        "\"cmrn:demo:card/x\"",
        "\"cmrn:DEMO:card/X@0123\"",
        "\"card/x\"",
        "\"x\"",
    ] {
        let rig = Rig::new();
        let x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
        rig.write_new(&file(
            "The new card",
            "o/r",
            &format!("relies_on = [{relies}]\n"),
        ));
        let api = api(vec![x]);
        let out = rig.create(&api, &[]);
        let (_, err) = text(&out);
        assert!(out.status.success(), "{relies}: {err}");
        assert_eq!(
            message(&rig.origin(), "main"),
            "Add cards/demo/new.md\n\nRegistered beside these planned cards:\nx: relied on",
            "{relies}"
        );
    }
}

/// One answer names one card: a card of one id in two epochs is two cards to answer.
#[test]
fn an_answer_is_for_one_epochs_card() {
    let rig = Rig::new();
    let here = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
    let mut there = card(
        "x",
        &rig.add_in("prior", "x", &file("X before", "o/r", ""), 1_000),
        1,
    );
    there.epoch = "prior";
    let before = rig.origin_main();
    // Relied on in the other epoch: this epoch's `x` is still unanswered.
    rig.write_new(&file(
        "The new card",
        "o/r",
        "relies_on = [\"cmrn:prior:card/x\"]\n",
    ));
    let two = api(vec![here, there.clone()]);
    let out = rig.create(&two, &[]);
    let err = refused(&rig, &two, &before, &out);
    assert!(err.contains("Unanswered: x\n"), "{err}");
    assert!(err.contains("answered: relied on"), "{err}");
    // A bare id answers this epoch's card, not the other.
    rig.write_new(&file("The new card", "o/r", ""));
    let out = rig.create(&two, &["--alone", "x=apart"]);
    let err = refused(&rig, &two, &before, &out);
    assert!(err.contains("Unanswered: prior:x\n"), "{err}");
    // Two other epochs' cards of one id: a bare id is refused, naming both.
    let mut third_x = card(
        "x",
        &rig.add_in("third", "x", &file("X third", "o/r", ""), 1_000),
        1,
    );
    third_x.epoch = "third";
    let before = rig.origin_main();
    let api = api(vec![there, third_x]);
    let out = rig.create(&api, &["--alone", "x=apart"]);
    let err = refused(&rig, &api, &before, &out);
    assert!(
        err.contains(
            "--alone names x, a card to answer in epochs prior and third: name each as <epoch>:x"
        ),
        "{err}"
    );
    let out = rig.create(&api, &["--alone", "prior:x,third:x=apart"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said = message(&rig.origin(), "main");
    assert!(
        said.contains("prior:x: alone: apart\nthird:x: alone: apart"),
        "{said}"
    );
}

#[test]
fn cards_in_progress_and_on_a_persons_lane_are_shown_and_need_no_answer() {
    let rig = Rig::new();
    let add = |id: &'static str| card(id, &rig.add(id, &file(id, "o/r", ""), 1_000), 1);
    let mut working = add("working");
    working.state = "working";
    let mut submitted = add("submitted");
    submitted.state = "submitted";
    let mut in_flight = add("in-flight");
    in_flight.submissions = 1;
    let mut claimed = add("claimed");
    claimed.claimed = true;
    let question = file("Question", "o/r", "").replace("\"change\"", "\"owner-question\"");
    let mut asked = card("asked", &rig.add("asked", &question, 1_000), 1);
    asked.lane = "owner";
    let mut mac = add("mac-card");
    mac.lane = "MAC";
    rig.write_new(&file("The new card", "o/r", ""));
    let shown = api(vec![working, submitted, in_flight, claimed, asked, mac]);
    let out = rig.create(&shown, &[]);
    let (_, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert_eq!(creations(&shown).len(), 1);
    assert_eq!(
        message(&rig.origin(), "main"),
        "Add cards/demo/new.md\n\nLive beside it: working, submitted, in-flight, claimed, asked, mac-card"
    );

    // Shown with their states beside a card to answer.
    let rig = Rig::new();
    let mut working = card("w", &rig.add("w", &file("W", "o/r", ""), 1_000), 1);
    working.state = "working";
    let mut in_flight = card("f", &rig.add("f", &file("F", "o/r", ""), 1_000), 2);
    in_flight.submissions = 2;
    let mut asked = card("q", &rig.add("q", &question, 1_000), 1);
    asked.lane = "owner";
    let open = card("o", &rig.add("o", &file("O", "o/r", ""), 1_000), 3);
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(vec![working, in_flight, asked, open]);
    let out = rig.create(&api, &[]);
    let err = refused(&rig, &api, &before, &out);
    for shown in [
        "  w (working, on lane lane-a): W",
        "  f (planned, a pull request in flight, on lane lane-a): F",
        "  q (planned, on lane owner): Question",
    ] {
        assert!(err.contains(shown), "{shown}: {err}");
    }
    assert!(err.contains("Unanswered: o\n"), "{err}");
}

/// Each of these boards holds a card that is not listed: the registration goes through.
#[test]
fn none_of_these_is_listed() {
    type Case = (&'static str, &'static str, fn(&Rig) -> Vec<Card>);
    let cases: [Case; 6] = [
        ("another repository", "", |rig| {
            vec![card(
                "x",
                &rig.add("x", &file("X", "o/other", ""), 1_000),
                1,
            )]
        }),
        ("shipped and cancelled", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
            x.state = "shipped";
            let mut y = card("y", &rig.add("y", &file("Y", "o/r", ""), 1_000), 2);
            y.state = "cancelled";
            vec![x, y]
        }),
        ("a gate card and a bug card", "", |rig| {
            let mut x = card("x", &rig.add("x", &file("X", "o/other", ""), 1_000), 3);
            x.waits_on = vec![("x~pre~1", "preflight")];
            let mut gate = bug("x~pre~1", 1);
            gate.subject = Some("x");
            gate.lane = "preflight";
            let mut fault = bug("x~bug~1", 2);
            fault.subject = Some("x");
            vec![x, gate, fault, bug("hand-bug", 4)]
        }),
        ("another repository in another epoch", "", |rig| {
            let mut x = card(
                "x",
                &rig.add_in("prior", "x", &file("X", "o/other", ""), 1_000),
                1,
            );
            x.epoch = "prior";
            vec![x]
        }),
        ("the new card itself, registered again", "", |rig| {
            vec![card(
                "new",
                &rig.add("new", &file("The new card", "o/r", ""), 1_000),
                1,
            )]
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
        let said = message(&rig.origin(), "main");
        assert!(!said.contains("beside"), "{case}: {said}");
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
        let err = refused(&rig, &api, &before, &out);
        assert!(err.contains("  other: The other card"), "{case}: {err}");
        assert!(err.contains("Unanswered: other"), "{case}: {err}");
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

#[test]
fn an_epoch_whose_board_cannot_be_read_stops_the_registration_and_is_named() {
    let rig = Rig::new();
    rig.write_new(&file("The new card", "o/r", ""));
    let before = rig.origin_main();
    // An epoch with a read token that the API won't read.
    std::fs::create_dir_all(rig.tokens.join("shut")).unwrap();
    std::fs::copy(
        rig.tokens.join("demo/read.jwt"),
        rig.tokens.join("shut/read.jwt"),
    )
    .unwrap();
    let api = api_with(Vec::new(), &["shut"]);
    // On a person's lane the line is not checked: the neighbour check reads it, and stops.
    let out = rig.create_on("owner", &api, &[]);
    let err = refused(&rig, &api, &before, &out);
    assert!(
        err.contains(
            "epoch shut can't be read, so the live cards beside the new one can't be listed"
        ),
        "{err}"
    );
    // A folder beside the card's that names an epoch the API won't read stops it too.
    std::fs::remove_dir_all(rig.tokens.join("shut")).unwrap();
    std::fs::create_dir_all(rig.work.join("cards/shut")).unwrap();
    let out = rig.create_on("owner", &api, &[]);
    let err = refused(&rig, &api, &before, &out);
    assert!(err.contains("epoch shut can't be read"), "{err}");
    // A folder the API knows no epoch by is not one: nothing stops.
    std::fs::remove_dir_all(rig.work.join("cards/shut")).unwrap();
    std::fs::create_dir_all(rig.work.join("cards/ghost")).unwrap();
    let out = rig.create_on("owner", &api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
}

/// A registration that goes ahead lists both groups in full on stderr before it pushes, from
/// the checkout and from a commit main holds: the marks, states and unread files the commit
/// body leaves out.
#[test]
fn a_registration_that_goes_ahead_lists_both_groups_in_full() {
    let rig = Rig::new();
    let start = rig.origin_main();
    // Its file is not at its pin.
    let mut busy = card("busy", &start, 1);
    busy.state = "working";
    let question = file("Question", "o/r", "").replace("\"change\"", "\"owner-question\"");
    let mut asked = card("asked", &rig.add("asked", &question, 1_000), 2);
    asked.lane = "owner";
    asked.waits_on = vec![("asked~bug~1", "owner")];
    let mut beside = card(
        "beside",
        &rig.add("beside", &file("B", "o/r", ""), 1_000),
        3,
    );
    beside.lane = "lane-b";
    beside.waits_on = vec![("beside~bug~1", "lane-b")];
    let cards = vec![
        busy,
        asked,
        bug("asked~bug~1", 4),
        beside,
        bug("beside~bug~1", 5),
    ];
    rig.write_new(&file("The new card", "o/r", ""));
    sh(&rig.work, &["add", "cards/demo/new.md"]);
    let at = commit(&rig.work, &[], "the new card");
    for more in [&[][..], &["--at", at.as_str()][..]] {
        let api = api(cards.clone());
        let mut args = vec!["--alone", "beside=apart"];
        args.extend_from_slice(more);
        let out = rig.create(&api, &args);
        let (_, err) = text(&out);
        assert!(out.status.success(), "{more:?}: {err}");
        assert_eq!(creations(&api).len(), 1);
        let listed = "new goes ahead beside these live cards of its repository:\nTo answer, planned and never submitted:\n  beside (on lane lane-b; waits on a bug card (it sits)): B; waits on beside~bug~1\n    answered: alone: apart\nFor information, nothing to answer:\n  busy (working, on lane lane-a): repository unknown";
        assert!(err.contains(listed), "{more:?}: {err}");
        assert!(
            err.contains("  asked (planned, on lane owner): Question; waits on asked~bug~1"),
            "{more:?}: {err}"
        );
    }
}

/// `relied on by` follows each waiter's own pins: with a card of one id in two epochs, it marks
/// the one the waiter relies on, and names a waiter of another epoch with its epoch.
#[test]
fn relied_on_by_marks_the_card_the_waiter_pins() {
    let rig = Rig::new();
    let here = card("x", &rig.add("x", &file("X here", "o/r", ""), 1_000), 1);
    let mut there = card(
        "x",
        &rig.add_in("prior", "x", &file("X there", "o/r", ""), 1_000),
        1,
    );
    there.epoch = "prior";
    // In this epoch, waiting on `x` by its bare id, but pinned to the other epoch's.
    let mut waiter = card(
        "waiter",
        &rig.add("waiter", &file("Waiter", "o/other", ""), 1_000),
        2,
    );
    waiter.waits_on = vec![("x", "lane-a")];
    waiter.relies_on = vec![("prior", "x")];
    // In the other epoch, pinned to this epoch's.
    let mut far = card(
        "far",
        &rig.add_in("prior", "far", &file("Far", "o/other", ""), 1_000),
        2,
    );
    far.epoch = "prior";
    far.relies_on = vec![("demo", "x")];
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(vec![here, there, waiter, far]);
    let out = rig.create(&api, &[]);
    let err = refused(&rig, &api, &before, &out);
    assert!(
        err.contains("\n  x (relied on by prior:far): X here\n"),
        "{err}"
    );
    assert!(
        err.contains("\n  prior:x (in epoch prior; relied on by waiter): X there\n"),
        "{err}"
    );
}

/// A bug card is one the board gives a subject: a work card whose id has `~bug~` in it is
/// listed, and waiting on one does not make a card sit.
#[test]
fn a_work_card_named_like_a_bug_card_is_listed_and_does_not_sit() {
    let rig = Rig::new();
    let named = card(
        "x~bug~1",
        &rig.add("x~bug~1", &file("Named", "o/r", ""), 1_000),
        1,
    );
    let report = card(
        "fix~bug~report",
        &rig.add("fix~bug~report", &file("Report", "o/other", ""), 1_000),
        2,
    );
    let mut waits = card(
        "waits",
        &rig.add("waits", &file("Waits", "o/r", ""), 1_000),
        3,
    );
    waits.waits_on = vec![("fix~bug~report", "lane-a")];
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(vec![named, report, waits]);
    let out = rig.create(&api, &[]);
    let err = refused(&rig, &api, &before, &out);
    assert!(err.contains("\n  x~bug~1: Named\n"), "{err}");
    assert!(
        err.contains("\n  waits: Waits; waits on fix~bug~report\n"),
        "{err}"
    );
    assert!(err.contains("Unanswered: x~bug~1, waits\n"), "{err}");
}

/// An `--alone` on a card the header relies on keeps both answers.
#[test]
fn an_alone_on_a_relied_on_card_keeps_relied_on() {
    let rig = Rig::new();
    let x = card("x", &rig.add("x", &file("X", "o/r", ""), 1_000), 1);
    rig.write_new(&file("The new card", "o/r", "relies_on = [\"x\"]\n"));
    let api = api(vec![x]);
    let out = rig.create(&api, &["--alone", "x=independent"]);
    let (_, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert!(
        err.contains("answered: relied on; alone: independent"),
        "{err}"
    );
    assert_eq!(
        message(&rig.origin(), "main"),
        "Add cards/demo/new.md\n\nRegistered beside these planned cards:\nx: relied on; alone: independent"
    );
}

/// The fold's cancel for a card of another epoch names that epoch, and the card by its bare id.
#[test]
fn the_fold_for_a_card_of_another_epoch_cancels_it_in_its_epoch() {
    let rig = Rig::new();
    let mut far = card(
        "far",
        &rig.add_in("prior", "far", &file("Far", "o/r", ""), 1_000),
        1,
    );
    far.epoch = "prior";
    let before = rig.origin_main();
    rig.write_new(&file("The new card", "o/r", ""));
    let api = api(vec![far]);
    let out = rig.create(&api, &[]);
    let err = refused(&rig, &api, &before, &out);
    assert!(
        err.contains(
            "prior:far: `cm --epoch prior card cancel --card far --dependents keep --reason \"folded into <new id>\"`"
        ),
        "{err}"
    );
}
