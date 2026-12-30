//! The scan reads a stand-in's cards and a repository built here, and writes
//! only the pairs over the bar.
#![allow(clippy::disallowed_methods)]

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use common::{Request, StandIn, cm_command, problem, repository, sh, text, token, tool};
use serde_json::{Value, json};

const DAY: u64 = 24 * 60 * 60;
/// The day the fixtures' history starts.
const START: u64 = 1_780_000_000;

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// `count` lines of code that no other `name` shares.
fn lines(name: &str, count: usize) -> String {
    (0..count)
        .map(|i| format!("let {name}_{i} = {i};\n"))
        .collect()
}

struct Epoch {
    name: String,
    events: Vec<Value>,
    live: Vec<String>,
    /// Cards on a person's lane.
    people: Vec<String>,
}

impl Epoch {
    fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            events: Vec::new(),
            live: Vec::new(),
            people: Vec::new(),
        }
    }

    fn push(&mut self, verb: &str, event: Value, receipt: Option<Value>) {
        let mut row = json!({"seq": self.events.len() + 1, "at": START, "actor": "a",
            "verb": verb, "event": event, "opened": []});
        row["event"]["verb"] = json!(verb);
        if let Some(receipt) = receipt {
            row["receipt"] = receipt;
        }
        self.events.push(row);
    }

    fn create(&mut self, card: &str, parent: Option<&str>) {
        let mut event = json!({"lane": "build", "file": {"hash": "0".repeat(64),
            "reference": format!("cmrn:{}:card/{card}@{}", self.name, "1".repeat(40))}});
        if let Some(parent) = parent {
            event["parent"] = json!({"card": parent, "front": true, "generation": 1});
        }
        self.push(
            "create",
            event,
            Some(json!({"kind": "created", "card": card})),
        );
    }

    /// `card` made in the place of `old`, which it doesn't say it follows.
    fn supersede(&mut self, card: &str, old: &str, follows: Option<&str>) {
        let pin = |card: &str| {
            json!({"hash": "0".repeat(64),
            "reference": format!("cmrn:{}:card/{card}@{}", self.name, "1".repeat(40))})
        };
        let mut create = json!({"lane": "build", "file": pin(card)});
        if let Some(follows) = follows {
            create["follows"] = json!(follows);
        }
        let event = json!({"create": create, "replaced": [pin(old)], "reason": "one change"});
        let receipt = json!({"kind": "superseded", "card": card, "replaced": [pin(old)],
            "waiting": []});
        self.push("supersede", event, Some(receipt));
    }

    fn submit(&mut self, card: &str, revision: Value) {
        let event = json!({"card": card, "generation": 1, "adopts": [], "revision": revision});
        self.push("submit", event, None);
    }

    fn pull(&mut self, card: &str, repo: &str, number: u64) {
        let pull = format!("https://forge.invalid/{repo}/pull/{number}");
        self.submit(
            card,
            json!({"kind": "pull", "patch": "2".repeat(40), "head": "3".repeat(40), "pull": pull}),
        );
    }

    /// Created and shipped by its ship gate at `merge`.
    fn ship(&mut self, card: &str, merge: &str) {
        self.create(card, None);
        self.accept(card, merge);
    }

    fn accept(&mut self, card: &str, merge: &str) {
        let event = json!({"card": format!("{card}~ship~1"), "generation": 1,
            "verdict": "accept", "findings": [], "merge_commit": merge});
        self.push("verdict", event, None);
    }

    fn force(&mut self, card: &str) {
        let event = json!({"card": card, "form": {"kind": "ship"}, "reason": "now"});
        self.push("force", event, None);
    }

    fn line(&self, card: &str, state: &str) -> Value {
        let person = self.people.iter().any(|p| p == card);
        let lane = if person { "disputes" } else { "build" };
        json!({"card": card, "lane": lane, "stale": [], "state": state, "waits_on": []})
    }

    fn answer(&self, rest: &str) -> Option<Value> {
        if rest == "/events" {
            return Some(json!({"lineage": "l-1", "page": "all", "entries": self.events}));
        }
        if rest == "/board" {
            let mut board: Value = serde_json::from_str(&common::empty_board()).unwrap();
            let live = self.live.iter().map(|card| self.line(card, "submitted"));
            board["cards"] = live.collect();
            return Some(board);
        }
        let card = rest.strip_prefix("/cards/")?;
        Some(
            json!({"detail": {"counters": {"asks": 0, "attempts": 1, "replaced": 0, "rounds": 0},
            "edits": 0, "generation": 1, "notes": [],
            "role": {"commits": [], "file": {"hash": "0".repeat(64), "reference": "r@1"},
                "kind": "work", "moves": 0, "pin": 1, "relies_on": []},
            "seat": {"band": "work", "position": 1}, "standing": {"kind": "planned"},
            "submissions": 1},
            "history": [], "line": self.line(card, "shipped"), "lineage": "l-1"}),
        )
    }
}

struct World {
    dir: tempfile::TempDir,
    work: PathBuf,
    day: u64,
}

impl World {
    fn new() -> Self {
        Self::starting(&[("README", "start\n")])
    }

    fn starting(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), files);
        let world = Self { dir, work, day: 0 };
        let root = world.root();
        common::github(root, &root.join("github"), "o/r", &root.join("origin.git"));
        world.settings("");
        world.gh("[]", "exit 1");
        world
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn settings(&self, more: &str) {
        let config = self.root().join("config/cm");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("settings.toml"), more).unwrap();
    }

    /// The forge: every commit's pull requests, and what a pull request's read does.
    fn gh(&self, pulls: &str, read: &str) {
        tool(
            &self.root().join("bin"),
            "gh",
            &format!(
                "case \"$*\" in\n*/pulls) echo '{pulls}' ;;\n*graphql*) {read} ;;\n*) exit 1 ;;\nesac"
            ),
        );
    }

    /// Commits `files` a day after the last commit; an empty text removes the file.
    fn commit(&mut self, files: &[(&str, &str)], message: &str) -> String {
        for (path, text) in files {
            let path = self.work.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            match text.is_empty() {
                true => std::fs::remove_file(path).unwrap(),
                false => std::fs::write(path, text).unwrap(),
            }
        }
        self.day += 1;
        let at = format!("@{} +0000", START + self.day * DAY);
        sh(&self.work, &["add", "--all"]);
        let out = Command::new("git")
            .current_dir(&self.work)
            .env("GIT_COMMITTER_DATE", at)
            .args(["commit", "-q", "-m", message])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        sh(&self.work, &["push", "-q", "origin", "HEAD:main"]);
        sh(&self.work, &["rev-parse", "HEAD"])
    }

    fn scan(&self, api: &StandIn, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.root().join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        cm_command()
            .current_dir(self.root())
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", self.root().join("tokens"))
            .env("CM_EPOCH", "demo")
            .env("HOME", self.root())
            .env("XDG_CONFIG_HOME", self.root().join("config"))
            .env("XDG_STATE_HOME", self.root().join("state"))
            .env("PATH", path)
            .args(["clobber", "scan", "--repo", "o/r"])
            .args(args)
            .output()
            .unwrap()
    }

    /// The pairs a dry run finds, as JSON.
    fn pairs(&self, epochs: Vec<Epoch>) -> Vec<Value> {
        self.report(epochs)["pairs"].as_array().unwrap().clone()
    }

    fn report(&self, epochs: Vec<Epoch>) -> Value {
        let api = self.api(epochs);
        let out = self.scan(&api, &["--dry-run", "--json"]);
        assert!(out.status.success(), "{:?}", text(&out));
        assert!(api.writes().is_empty());
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Serves `epochs`, with a read and a run token for each, and keeps what is put.
    fn api(&self, epochs: Vec<Epoch>) -> StandIn {
        for epoch in &epochs {
            token(&self.root().join("tokens"), &epoch.name, "read", None);
            token(&self.root().join("tokens"), &epoch.name, "run", None);
        }
        let held: Arc<Mutex<Vec<Value>>> = Arc::default();
        StandIn::start(move |req, _| answer(&epochs, &held, req))
    }
}

fn answer(epochs: &[Epoch], held: &Mutex<Vec<Value>>, req: &Request) -> (u16, String) {
    let found = epochs.iter().find_map(|epoch| {
        let rest = req
            .path
            .strip_prefix(&format!("/v1/epochs/{}/", epoch.name))?;
        Some((epoch, format!("/{rest}")))
    });
    let Some((epoch, rest)) = found else {
        return (404, problem("no_such_epoch", "missing"));
    };
    if rest != "/clobbers" {
        return match epoch.answer(&rest) {
            Some(found) => (200, found.to_string()),
            None => (404, problem("no_such_card", "missing")),
        };
    }
    let mut held = held.lock().unwrap();
    if req.method == "GET" {
        let own = held
            .iter()
            .filter(|row| row["epoch"] == epoch.name.as_str());
        let listed: Vec<&Value> = own.collect();
        return (200, json!({"candidates": listed}).to_string());
    }
    let mut receipts = Vec::new();
    for candidate in req.json()["candidates"].as_array().unwrap() {
        let id = held.len() + 1;
        held.push(json!({"epoch": epoch.name, "id": id, "previous": [], "candidate": candidate}));
        receipts.push(json!({"id": id, "held": false}));
    }
    (200, json!({"candidates": receipts}).to_string())
}

/// `first` lands 100 lines, and the commit after rewrites its first `count`.
fn rewritten(world: &mut World, count: usize) -> (String, String) {
    let first = world.commit(&[("a.rs", &lines("first", 100))], "first");
    let kept: String = lines("first", 100)
        .lines()
        .skip(count)
        .map(|l| format!("{l}\n"))
        .collect();
    let text = lines("second", count) + &kept;
    let second = world.commit(&[("a.rs", &text)], "second");
    (first, second)
}

#[test]
fn a_later_card_rewriting_some_lines_is_recorded_once() {
    let mut world = World::new();
    let (first, second) = rewritten(&mut world, 30);
    let mut demo = Epoch::new("demo");
    demo.ship("first", &first);
    let mut next = Epoch::new("next");
    next.create("second", None);
    next.pull("second", "o/r", 12);
    next.accept("second", &second);
    let api = world.api(vec![demo, next]);

    let out = world.scan(&api, &[]);
    let (plain, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert!(
        plain.contains(&format!(
            "demo:first  {second}  card second  30 of 100  some  1  recorded"
        )),
        "{plain}"
    );
    assert!(
        plain.contains(
            "2 cards read, 1 commits walked, 1 pairs over the bar, 0 already held, 0 cards skipped"
        ),
        "{plain}"
    );
    let writes = api.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(
        (&*writes[0].method, &*writes[0].path),
        ("PUT", "/v1/epochs/demo/clobbers")
    );
    let mut sent = writes[0].json()["candidates"][0].clone();
    assert!(sent["scanned_at"].take().as_u64().unwrap() > 0);
    assert!(
        sent["scanner_version"]
            .take()
            .as_str()
            .unwrap()
            .starts_with("cm ")
    );
    assert_eq!(
        sent,
        json!({"card": "first", "repo": "o/r", "merge_commit": first, "clobbering_commit": second,
            "who": "card", "clobbering_card": "second", "pr": "https://forge.invalid/o/r/pull/12",
            "rewritten_lines": 30, "moved_lines": 0, "card_lines": 100, "extent": "some",
            "days_after_merge": 1, "scanned_at": null, "scanner_version": null})
    );

    let out = world.scan(&api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    let plain = text(&out).0;
    assert!(
        plain.contains("already held\n") && plain.contains("1 already held"),
        "{plain}"
    );
    assert_eq!(api.writes().len(), 1);
}

#[test]
fn moves_and_whitespace_are_not_rewrites() {
    let mut world = World::new();
    let sums: String = (0..20).map(|i| format!("total{i}=a{i}+b{i};\n")).collect();
    let first = world.commit(&[("a.rs", &lines("first", 40)), ("s.rs", &sums)], "first");
    world.commit(
        &[("a.rs", ""), ("b.rs", &lines("first", 40))],
        "move across files",
    );
    let spaced = sums
        .replace('+', " + ")
        .replace('=', " = ")
        .replace("total", "    total");
    world.commit(&[("s.rs", &spaced)], "space out");
    let mut demo = Epoch::new("demo");
    demo.ship("first", &first);
    let report = world.report(vec![demo]);
    assert_eq!(report["pairs"], json!([]));
    assert_eq!(report["commits_walked"], 2);
}

/// A card that moved 150 lines to another file and added 20 has 20 lines of its own.
#[test]
fn lines_a_card_only_moved_are_not_its_lines() {
    let old = lines("old", 150);
    let split = |world: &mut World| {
        let text = old.clone() + &lines("first", 20);
        world.commit(&[("a.rs", ""), ("b/a.rs", &text)], "split")
    };
    let demo = |first: &str| {
        let mut demo = Epoch::new("demo");
        demo.ship("first", first);
        vec![demo]
    };
    let counts = |pair: &Value| {
        let c = &pair["candidate"];
        ["rewritten_lines", "moved_lines", "card_lines", "extent"].map(|key| c[key].clone())
    };

    // Both files keep a line, so that Git sees no rename.
    let mut world = World::starting(&[("a.rs", &old), ("b/a.rs", "mod a;\n")]);
    let first = split(&mut world);
    let moved = lines("other", 60) + &old.lines().skip(60).collect::<Vec<_>>().join("\n");
    let text = format!("{moved}\n{}", lines("first", 20));
    world.commit(&[("b/a.rs", &text)], "rewrite what the card moved");
    assert_eq!(world.pairs(demo(&first)), [Value::Null; 0]);
    let own: String = lines("first", 20)
        .lines()
        .skip(10)
        .map(|l| format!("{l}\n"))
        .collect();
    let text = format!("{moved}\n{}{own}", lines("second", 10));
    let second = world.commit(&[("b/a.rs", &text)], "rewrite half of what it added");
    let pairs = world.pairs(demo(&first));
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    assert_eq!(pairs[0]["candidate"]["clobbering_commit"], *second);
    assert_eq!(
        counts(&pairs[0]),
        [json!(10), json!(0), json!(20), json!("most")]
    );

    let mut world = World::starting(&[("a.rs", &old), ("b/a.rs", "mod a;\n")]);
    let first = split(&mut world);
    world.commit(
        &[("a.rs", &old), ("b/a.rs", "mod a;\n")],
        &format!("Revert \"split\"\n\nThis reverts commit {first}."),
    );
    let pairs = world.pairs(demo(&first));
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    assert_eq!(pairs[0]["candidate"]["who"], "revert");
    assert_eq!(
        counts(&pairs[0]),
        [json!(20), json!(0), json!(20), json!("all")]
    );
}

#[test]
fn a_held_pair_is_named_even_when_the_forge_cannot_be_read() {
    let mut world = World::new();
    let (first, second) = rewritten(&mut world, 30);
    let third = world.commit(&[("a.rs", &lines("third", 100))], "third");
    let mut demo = Epoch::new("demo");
    demo.ship("first", &first);
    let api = world.api(vec![demo]);
    world.settings("[clobber]\nmin_share = 50\n");
    let out = world.scan(&api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    world.settings("");
    tool(&world.root().join("bin"), "gh", "exit 1");
    let out = world.scan(&api, &["--dry-run"]);
    let (plain, err) = text(&out);
    assert!(!out.status.success() && err.contains(&second), "{err}");
    for (commit, standing) in [(&second, "not recorded"), (&third, "already held")] {
        let row = plain.lines().find(|l| l.contains(&**commit)).unwrap();
        assert!(row.ends_with(standing), "{plain}");
    }
    assert!(plain.contains("1 already held"), "{plain}");
}

#[test]
fn a_card_on_the_same_line_is_not_a_pair() {
    let mut world = World::new();
    let (first, second) = rewritten(&mut world, 60);
    for (card, parent, found) in [
        ("repair", Some("first~bug~1"), 0),
        ("first-2", None, 0),
        ("repair", None, 1),
    ] {
        let mut demo = Epoch::new("demo");
        demo.ship("first", &first);
        demo.create(card, parent);
        demo.accept(card, &second);
        let pairs = world.pairs(vec![demo]);
        assert_eq!(pairs.len(), found, "{card} {parent:?}: {pairs:?}");
        if found == 1 {
            assert_eq!(pairs[0]["candidate"]["extent"], "most");
        }
    }
    // A version says the card it follows, whatever its name.
    let mut demo = Epoch::new("demo");
    demo.ship("first", &first);
    demo.create("repair", None);
    demo.events.last_mut().unwrap()["event"]["follows"] = json!("first");
    demo.accept("repair", &second);
    let pairs = world.pairs(vec![demo]);
    assert!(pairs.is_empty(), "{pairs:?}");
}

#[test]
fn a_card_made_in_the_place_of_others_is_scanned_and_joins_the_line_it_follows() {
    let mut world = World::new();
    let (first, second) = rewritten(&mut world, 60);
    for (follows, found) in [(None, 1), (Some("first"), 0)] {
        let mut demo = Epoch::new("demo");
        demo.ship("first", &first);
        demo.create("old", None);
        demo.supersede("joined", "old", follows);
        demo.accept("joined", &second);
        let pairs = world.pairs(vec![demo]);
        assert_eq!(pairs.len(), found, "{follows:?}: {pairs:?}");
        if found == 1 {
            assert_eq!(pairs[0]["candidate"]["clobbering_card"], "joined");
        }
    }
}

#[test]
fn a_revert_is_a_pair_whatever_its_size() {
    let mut world = World::new();
    let first = world.commit(&[("a.rs", &lines("first", 3))], "first");
    let message = format!("Revert \"first\"\n\nThis reverts commit {first}.");
    let reverted = world.commit(&[("a.rs", "")], &message);
    let landed =
        json!([{"html_url": "https://forge.invalid/o/r/pull/9", "merge_commit_sha": reverted}]);
    world.gh(&landed.to_string(), "exit 1");
    let second = world.commit(&[("b.rs", &lines("second", 3))], "second");
    let button = world.commit(&[("b.rs", "")], "Revert \"second\" (#8)\n\nReverts o/r#7");
    world.commit(&[("b.rs", &lines("other", 3))], "Reverts o/r#71");
    let mut demo = Epoch::new("demo");
    demo.ship("first", &first);
    demo.create("second", None);
    demo.pull("second", "o/r", 7);
    demo.accept("second", &second);
    let pairs = world.pairs(vec![demo]);
    assert_eq!(pairs.len(), 2, "{pairs:?}");
    for (pair, commit) in pairs.iter().zip([&reverted, &button]) {
        let c = &pair["candidate"];
        assert_eq!(c["clobbering_commit"], **commit);
        assert_eq!((&c["who"], &c["extent"]), (&json!("revert"), &json!("all")));
        assert_eq!(
            (&c["rewritten_lines"], &c["card_lines"]),
            (&json!(3), &json!(3))
        );
    }
    assert_eq!(
        pairs[0]["candidate"]["pr"],
        "https://forge.invalid/o/r/pull/9"
    );
    assert!(pairs[1]["candidate"].get("pr").is_none());
}

#[test]
fn forced_ships_resolve_through_the_forge_or_their_commit() {
    let mut world = World::new();
    let (forced, _) = rewritten(&mut world, 30);
    let direct = world.commit(&[("d.rs", &lines("direct", 20))], "direct");
    let last = world.commit(&[("d.rs", &lines("session", 20))], "a session's change");
    let read = |state: &str, merge: Value| {
        json!({"data": {"viewer": {"login": "a"}, "repository": {"pullRequest": {
            "id": "P", "state": state, "mergeable": "UNKNOWN", "baseRefName": "main",
            "headRefOid": "3", "isMergeQueueEnabled": false, "mergeCommit": merge,
            "timelineItems": {"nodes": []}}}}})
        .to_string()
    };
    world.gh(
        "[]",
        &format!(
            "case \"$*\" in *number=5*) echo '{}' ;; *number=6*) echo '{}' ;; *number=7*) echo '{}' ;; *) exit 1 ;; esac",
            read("MERGED", json!({"oid": forced})),
            read("CLOSED", Value::Null),
            read("MERGED", Value::Null)
        ),
    );
    let mut demo = Epoch::new("demo");
    for (card, number) in [("merged", 5), ("closed", 6), ("unnamed", 7)] {
        demo.create(card, None);
        demo.pull(card, "o/r", number);
        demo.force(card);
    }
    demo.create("elsewhere", None);
    demo.pull("elsewhere", "o/other", 5);
    demo.force("elsewhere");
    demo.create("nothing", None);
    demo.force("nothing");
    for (card, commit) in [
        ("direct", &direct),
        ("answer", &direct),
        ("off", &"4".repeat(40)),
    ] {
        demo.create(card, None);
        demo.submit(card, json!({"kind": "commit", "commit": commit}));
    }
    demo.people.push("answer".to_owned());
    demo.create("building", None);
    demo.pull("building", "o/r", 99);
    demo.live.push("building".to_owned());

    let report = world.report(vec![demo]);
    assert_eq!(
        report["skipped"],
        json!({"never-submitted": ["demo:nothing"], "never-merged": ["demo:closed"],
            "unnamed": ["demo:unnamed"],
            "off-branch": ["demo:off"], "answer": ["demo:answer"]})
    );
    assert_eq!(report["cards_read"], 7);
    let found: Vec<_> = report["pairs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let c = &p["candidate"];
            (
                c["card"].as_str().unwrap(),
                c["who"].as_str().unwrap(),
                c["rewritten_lines"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        found,
        [("merged", "session", 30), ("direct", "session", 20)]
    );
    assert_eq!(report["pairs"][1]["candidate"]["clobbering_commit"], *last);
}

#[test]
fn the_bar_the_window_and_the_ignored_paths_come_from_settings() {
    let mut world = World::new();
    let (first, _) = rewritten(&mut world, 9);
    let epochs = || {
        let mut demo = Epoch::new("demo");
        demo.ship("first", &first);
        vec![demo]
    };
    assert!(world.pairs(epochs()).is_empty());
    world.settings("[clobber]\nmin_lines = 9\n");
    assert!(world.pairs(epochs()).is_empty(), "9 of 100 is under 10%");
    let bar = "[clobber]\nmin_lines = 9\nmin_share = 9\n";
    world.settings(bar);
    assert_eq!(world.pairs(epochs()).len(), 1);
    for ignored in ["a.rs", "*.rs"] {
        world.settings(&format!("{bar}[clobber.ignore]\n\"o/R\" = [{ignored:?}]\n"));
        assert!(world.pairs(epochs()).is_empty(), "{ignored}");
    }
    world.settings(&format!(
        "{bar}[clobber.ignore]\n\"o/r\" = [\"src/*.rs\"]\n"
    ));
    let out = world.scan(&world.api(epochs()), &["--dry-run"]);
    assert!(
        !out.status.success() && text(&out).1.contains("src/*.rs"),
        "{:?}",
        text(&out)
    );

    // The commit 31 days after the merge is out of the window, and in a longer one.
    world.settings("");
    world.day += 29;
    world.commit(&[("a.rs", &lines("late", 100))], "late");
    assert!(world.pairs(epochs()).is_empty());
    world.settings("[clobber]\nwindow_days = 31\n");
    let pairs = world.pairs(epochs());
    assert_eq!(pairs.len(), 1);
    assert_eq!(pairs[0]["candidate"]["days_after_merge"], 31);
    assert_eq!(pairs[0]["candidate"]["extent"], "all");
}

#[test]
fn one_epoch_that_cannot_be_written_or_was_pruned_stops_no_other() {
    let mut world = World::new();
    let (first, _) = rewritten(&mut world, 30);
    let mut epochs = Vec::new();
    for name in ["demo", "next"] {
        let mut epoch = Epoch::new(name);
        epoch.ship("first", &first);
        epochs.push(epoch);
    }
    let mut old = Epoch::new("old");
    old.events
        .push(json!({"seq": 1, "at": START, "actor": "a", "verb": "prune"}));
    epochs.push(old);
    let api = world.api(epochs);
    std::fs::remove_file(world.root().join("tokens/demo/@run.jwt")).unwrap();
    let out = world.scan(&api, &[]);
    let (plain, err) = text(&out);
    assert!(!out.status.success());
    assert!(
        err.contains("epoch demo: ") && err.contains("run.jwt"),
        "{err}"
    );
    assert!(err.contains("epoch old's events were pruned"), "{err}");
    assert!(
        plain.contains("  not recorded\n") && plain.contains("  recorded\n"),
        "{plain}"
    );
    let writes = api.writes();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].path, "/v1/epochs/next/clobbers");
}

#[test]
fn a_root_commit_and_a_misdated_one_hide_no_pair() {
    let mut world = World::starting(&[("a.rs", &lines("first", 20))]);
    // The root was committed now, before the fixtures' first day.
    world.day = (now() - START) / DAY + 1;
    let first = sh(&world.work, &["rev-parse", "HEAD"]);
    world.commit(&[("b.rs", &lines("between", 20))], "between");
    let day = world.day;
    world.day += 300;
    let second = world.commit(&[("c.rs", &lines("second", 20))], "a clock ahead");
    world.day = day;
    let later = world.commit(&[("a.rs", &lines("later", 20))], "later");
    let mut demo = Epoch::new("demo");
    demo.ship("first", &first);
    demo.ship("second", &second);
    let pairs = world.pairs(vec![demo]);
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    let c = &pairs[0]["candidate"];
    assert_eq!((&c["card"], &c["extent"]), (&json!("first"), &json!("all")));
    assert_eq!(c["clobbering_commit"], *later);
}

/// This repository's own history: #250 (68f32d5) reverted #246 (8864f37). Needs a complete
/// clone, which CI's checkout is not. CM_SCAN_CARD names the card in the output.
#[test]
#[ignore = "needs this repository's full history"]
fn this_repositorys_own_revert_is_found() {
    const LANDED: &str = "8864f371483ed08d4983a3d7c7176d3dede9a03c";
    const REVERT: &str = "68f32d502cc5215213861d87c8f4dcc9b04e6fa2";
    let world = World::new();
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let origin = world.root().join("origin.git");
    sh(
        here,
        &[
            "push",
            "-q",
            "--force",
            origin.to_str().unwrap(),
            "HEAD:refs/heads/main",
        ],
    );
    let card = std::env::var("CM_SCAN_CARD").unwrap_or_else(|_| "commands-4".to_owned());
    let mut demo = Epoch::new("demo");
    demo.ship(&card, LANDED);
    let pairs = world.pairs(vec![demo]);
    let found: Vec<_> = pairs
        .iter()
        .map(|p| &p["candidate"])
        .filter(|c| c["clobbering_commit"] == REVERT)
        .collect();
    assert_eq!(found.len(), 1, "{pairs:?}");
    assert_eq!(
        (&found[0]["card"], &found[0]["who"], &found[0]["extent"]),
        (&json!(card), &json!("revert"), &json!("all"))
    );
    println!("{}", found[0]);
}
