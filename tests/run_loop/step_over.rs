//! The merge lane steps over a card that would conflict again with a change about to land.

use super::*;

/// `card-1` waits on the merge lane, in conflict with main in `shared`. Main has moved on, and
/// `card-2` holds whatever a test gives it.
struct Scene {
    rig: Rig,
    settings: String,
    /// Each card's submission: the pull request's repository, and the head.
    submitted: Vec<(&'static str, String, String)>,
    /// What the board says of `card-2` until it lands.
    ahead: Value,
    claimable: &'static [&'static str],
}

fn ship_gate() -> Value {
    let mut gate = named::card("card-2~ship~1", "ship");
    gate["subject"] = json!("card-2");
    gate["state"] = json!("working");
    gate
}

fn branch(work: &Path, name: &str, files: &[(&str, &str)]) -> String {
    sh(work, &["checkout", "-qb", name, "base"]);
    for (path, text) in files {
        fs::write(work.join(path), text).unwrap();
    }
    sh(work, &["add", "--all"]);
    sh(work, &["commit", "-qm", name]);
    sh(work, &["push", "-q", "origin", name]);
    let head = sh(work, &["rev-parse", "HEAD"]);
    sh(work, &["checkout", "-q", "main"]);
    head
}

impl Scene {
    fn new(ahead: &[(&str, &str)]) -> Self {
        let rig = Rig::new();
        rig.configure(&[("merge", "codex-exec", "model-a", "high")]);
        repository(&rig.path("other"), &[("source", "another repository\n")]);
        let work = rig.path("work");
        commit(&work, &[("shared", "base\n")], "base");
        sh(&work, &["branch", "base"]);
        let waiting = branch(&work, "card-1", &[("source", "one\n"), ("shared", "one\n")]);
        let head = branch(&work, "card-2", ahead);
        commit(&work, &[("shared", "main\n")], "main moves on");
        let settings = format!(
            "[lanes.ship]\ncheckout = \"other/work\"\nlogs = \"logs/ship\"\n[repositories]\n\"o/r\" = {:?}\n",
            rig.path("origin.git")
        );
        Self {
            rig,
            settings,
            submitted: vec![
                ("card-1", "o/r".to_owned(), waiting),
                ("card-2", "o/r".to_owned(), head),
            ],
            ahead: ship_gate(),
            claimable: &["card-1"],
        }
    }

    fn submission(&self, seq: u64, card: &str, repository: &str, head: &str) -> Value {
        let pull = format!("https://forge.example.invalid/{repository}/pull/{seq}");
        json!({"seq": seq, "at": self.rig.now, "actor": "build", "verb": "submit", "opened": [],
            "event": {"verb": "submit", "card": card, "generation": 1, "adopts": [],
                "revision": {"kind": "pull", "patch": "0".repeat(40), "head": head, "pull": pull}}})
    }

    /// Runs the loop. `card-2` is on the board until the file `landed` exists. A claim takes
    /// its card out of the line, and its worker ends there.
    fn run(&self, extra: &[&str]) -> (StandIn, Runner) {
        let rig = &self.rig;
        let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
        rig.settings(&format!("{settings}{}", self.settings));
        let state = rig.basic(vec![]);
        let mut events = state.events.clone();
        for (card, repository, head) in &self.submitted {
            events.push(self.submission(events.len() as u64 + 1, card, repository, head));
        }
        let events = RefCell::new(events);
        let (now, ahead) = (rig.now, self.ahead.clone());
        let claimable = self.claimable;
        let landed = rig.path("landed");
        let claimed = RefCell::new(BTreeSet::new());
        let api = StandIn::start(move |req, _| match req.path.as_str() {
            "/health" => named::health("0.2.11"),
            DEMAND => {
                let claimed = claimed.borrow();
                let cards: Vec<_> = (claimable.iter().copied())
                    .filter(|card| !claimed.contains(*card))
                    .collect();
                let demand = json!({"lanes": [lane("merge", &cards, 1, 0)]});
                (200, demand.to_string())
            }
            BOARD => {
                let mut cards = vec![named::card("card-1", "merge")];
                if !landed.exists() {
                    cards.push(ahead.clone());
                }
                named::live(json!(cards))
            }
            path if path.starts_with(EVENTS) => {
                let log = json!({"lineage": "l-1", "page": "all", "entries": *events.borrow()});
                (200, log.to_string())
            }
            path if path.ends_with("/starts") => {
                let mut events = events.borrow_mut();
                let mut start = start_event(events.len() as u64 + 1, "merge", now);
                start["launch"] = req.json()["launch"].clone();
                events.push(start);
                state.answer(req)
            }
            path if path.ends_with("/claims") => {
                let card = req.json()["card"].as_str().unwrap().to_owned();
                claimed.borrow_mut().insert(card);
                let capped = json!({"kind": "capped", "repeated": false, "bugs": []});
                (200, capped.to_string())
            }
            // A named run reads the cards it is given and those the board's rows hang from.
            path if path.starts_with("/v1/epochs/demo/cards/") => {
                let card = path.rsplit('/').next().unwrap();
                let mut view = expired_view(&json!("past"), 1);
                view["line"] = named::card(card, "merge");
                (200, view.to_string())
            }
            _ => state.answer(req),
        });
        let mut command = rig.cmd(&api);
        command.env("CM_TEST_EVERY_MS", "200");
        let runner = rig.run_with_args(command, "1", extra);
        (api, runner)
    }

    fn land(&self) {
        let work = self.rig.path("work");
        sh(&work, &["merge", "-q", "--squash", "card-2"]);
        sh(&work, &["commit", "-qm", "card-2 lands"]);
        sh(&work, &["push", "-q", "origin", "main"]);
        fs::write(self.rig.path("landed"), "").unwrap();
    }

    /// Runs the loop until `card-1` starts, which must be in the first pass, and gives the log.
    fn starts_at_once(&self, extra: &[&str]) -> String {
        let (api, runner) = self.run(extra);
        let claim = calls(&api, "/claims", 1).remove(0);
        assert_eq!(claim.json()["card"], "card-1");
        let log = text(&runner.stop()).1;
        assert_eq!(passes_before_a_start(&api), 1, "{log}");
        assert!(!log.contains("stepping over"), "{log}");
        log
    }
}

fn passes_before_a_start(api: &StandIn) -> usize {
    (api.requests().iter())
        .take_while(|req| !req.path.ends_with("/starts"))
        .filter(|req| req.path == DEMAND)
        .count()
}

fn count(log: &str, text: &str) -> usize {
    run_lines(log).filter(|line| line.contains(text)).count()
}

fn waits_until_it_lands(scene: &Scene) {
    let (api, runner) = scene.run(&[]);
    calls(&api, DEMAND, 4);
    assert!(requests(&api, "/starts").is_empty());
    scene.land();
    let claim = calls(&api, "/claims", 1).remove(0);
    assert_eq!(claim.json()["card"], "card-1");
    let passes = requests(&api, DEMAND).len();
    calls(&api, DEMAND, passes + 2);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    let line =
        "stepping over card-1 until card-2 lands, which would leave it with a conflict in source";
    assert_eq!(count(&log, line), 1, "{log}");
    // Where the tests below find nothing when there was no reason to fetch.
    let clones = fs::read_dir(scene.rig.path(LANDING)).unwrap();
    assert_eq!(clones.count(), 1);
}

const LANDING: &str = "state/cm/demo/landing";
const CLASH: &[(&str, &str)] = &[("source", "two\n")];

#[test]
fn a_merge_starts_once_the_change_it_would_conflict_with_has_landed() {
    // The settings list this repository, and ship's checkout is another one's.
    waits_until_it_lands(&Scene::new(CLASH));
}

#[test]
fn a_merge_waits_for_a_change_in_the_repository_of_ships_checkout() {
    let mut scene = Scene::new(CLASH);
    let folder = scene.rig.dir.path().file_name().unwrap();
    let repository = format!("{}/origin", folder.to_str().unwrap());
    for (_, submitted, _) in &mut scene.submitted {
        submitted.clone_from(&repository);
    }
    scene.settings =
        "[lanes.ship]\ncheckout = \"work\"\nlogs = \"logs/ship\"\n[repositories]\n".to_owned();
    waits_until_it_lands(&scene);
}

/// The other merge conflicts with main itself, in the file `card-1` does too.
#[test]
fn a_merge_waits_for_another_merge_with_a_worker_and_a_submitted_head() {
    let mut scene = Scene::new(&[("source", "two\n"), ("shared", "two\n")]);
    scene.ahead = named::card("card-2", "merge");
    scene.ahead["state"] = json!("working");
    let (api, runner) = scene.run(&[]);
    calls(&api, DEMAND, 4);
    let log = text(&runner.stop()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    assert_eq!(count(&log, "a conflict in source"), 1, "{log}");
}

#[test]
fn a_merge_waits_for_a_ship_gate_with_nothing_left_to_wait_on() {
    let mut scene = Scene::new(CLASH);
    scene.ahead["state"] = json!("planned");
    let (api, runner) = scene.run(&[]);
    calls(&api, DEMAND, 4);
    let log = text(&runner.stop()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
}

#[test]
fn the_card_behind_a_stepped_over_merge_starts_in_the_same_pass() {
    let mut scene = Scene::new(CLASH);
    let head = branch(&scene.rig.path("work"), "card-3", &[("third", "three\n")]);
    scene.submitted.push(("card-3", "o/r".to_owned(), head));
    scene.claimable = &["card-1", "card-3"];
    let (api, runner) = scene.run(&[]);
    let claim = calls(&api, "/claims", 1).remove(0);
    assert_eq!(claim.json()["card"], "card-3");
    let log = text(&runner.stop()).1;
    assert_eq!(passes_before_a_start(&api), 1, "{log}");
    assert_eq!(count(&log, "stepping over card-1"), 1, "{log}");
}

#[test]
fn a_merge_starts_at_once_when_no_change_about_to_land_adds_a_conflict() {
    let different: &[(&str, &str)] = &[("third", "two\n")];
    // `card-1` already has this conflict with main.
    let already: &[(&str, &str)] = &[("shared", "two\n")];
    for files in [different, already] {
        let log = Scene::new(files).starts_at_once(&[]);
        assert_eq!(count(&log, "cm run: merge:"), 0, "{log}");
    }
}

#[test]
fn a_merge_starts_at_once_when_the_clashing_change_is_not_about_to_land() {
    let mut waiting = ship_gate();
    waiting["state"] = json!("planned");
    waiting["waits_on"] = json!([{"card": "card-2~review~1", "lane": "review"}]);
    // The lane also takes this gate, before any review.
    let mut check = ship_gate();
    check["card"] = json!("card-2~check~1");
    let queued = named::card("card-2", "merge");
    for ahead in [waiting, check, queued] {
        let mut scene = Scene::new(CLASH);
        scene.ahead = ahead;
        let log = scene.starts_at_once(&[]);
        assert_eq!(count(&log, "cm run: merge:"), 0, "{log}");
        assert!(!scene.rig.path(LANDING).exists());
    }
    let mut scene = Scene::new(CLASH);
    scene.submitted[1].1 = "o/another".to_owned();
    scene.starts_at_once(&[]);
}

#[test]
fn a_merge_starts_with_one_log_line_when_the_changes_cannot_be_compared() {
    let mut absent = Scene::new(CLASH);
    absent.submitted[1].2 = "f".repeat(40);
    let mut unlisted = Scene::new(CLASH);
    for (_, repository, _) in &mut unlisted.submitted {
        *repository = "o/another".to_owned();
    }
    let mut unsubmitted = Scene::new(CLASH);
    unsubmitted.submitted.truncate(1);
    for (scene, why) in [
        (absent, "ffffffff"),
        (unlisted, "no address to clone o/another"),
        (unsubmitted, "card-2 submitted no pull request"),
    ] {
        let log = scene.starts_at_once(&[]);
        assert_eq!(count(&log, "cm run: merge:"), 1, "{log}");
        assert_eq!(count(&log, "card-1 starts without a look"), 1, "{log}");
        assert_eq!(count(&log, why), 1, "{log}");
    }
}

#[test]
fn a_named_merge_is_never_stepped_over() {
    Scene::new(CLASH).starts_at_once(&["--card", "card-1"]);
}
