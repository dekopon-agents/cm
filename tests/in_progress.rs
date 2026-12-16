//! A card being built is ended only by force: `cm card cancel` and `cm card bug` read first,
//! and refuse, sending nothing, when they would end work in progress. The refusal prints the
//! forced way, and the forced way works.

#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::BTreeMap;
use std::process::Output;
use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{Value, json};

#[derive(Clone)]
struct Card {
    state: &'static str,
    submissions: u32,
    subject: Option<&'static str>,
    waits_on: Vec<&'static str>,
    /// The state the board shows, when it is newer than the card's own view.
    listed: Option<&'static str>,
}

fn card(state: &'static str, submissions: u32) -> Card {
    Card {
        state,
        submissions,
        subject: None,
        waits_on: Vec::new(),
        listed: None,
    }
}

fn gate(subject: &'static str, state: &'static str) -> Card {
    Card {
        subject: Some(subject),
        ..card(state, 0)
    }
}

type Cards = Arc<Mutex<BTreeMap<&'static str, Card>>>;

fn line(id: &str, c: &Card) -> Value {
    let mut line = json!({"card": id, "lane": "lane-a", "state": c.state, "stale": [],
        "waits_on": c.waits_on.iter().map(|w| json!({"card": w, "lane": "lane-a"})).collect::<Vec<_>>()});
    if let Some(subject) = c.subject {
        line["subject"] = json!(subject);
    }
    line
}

fn view(id: &str, c: &Card) -> Value {
    let standing = match c.state {
        "working" => {
            json!({"kind": "working", "generation": 1, "cut": false, "launch": "launch-1"})
        }
        "submitted" => json!({"kind": "submitted", "stage": 0, "submission": {"adopts": []}}),
        _ => json!({"kind": "planned"}),
    };
    json!({"line": line(id, c), "lineage": "l-1",
        "history": [{"seq": 4, "at": 1_800_000_000u64, "actor": "t", "verb": "claim",
            "event": {"verb": "claim", "lane": "lane-a", "launch": "launch-1", "card": id},
            "receipt": {"kind": "claimed", "card": id, "generation": 1}}],
        "detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
            "edits": 0, "generation": 1, "notes": [],
            "role": {"kind": "work", "commits": [], "moves": 0, "pin": 1, "relies_on": [],
                "file": {"hash": "00", "reference": "file"}},
            "seat": {"band": "work", "position": 1}, "standing": standing,
            "submissions": c.submissions}})
}

/// The stand-in: reads answer from `cards`; a forced release leaves a working or submitted
/// card planned and cancels its open gates, as the service does; every write is taken.
fn api(cards: &Cards) -> StandIn {
    let cards = cards.clone();
    StandIn::start(move |req, _| {
        let mut cards = cards.lock().unwrap();
        let path = req.path.split('?').next().unwrap().to_owned();
        let parts: Vec<&str> = path
            .trim_start_matches("/v1/epochs/demo/")
            .split('/')
            .collect();
        match (req.method.as_str(), parts.as_slice()) {
            ("GET", ["board"]) => {
                let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
                board["cards"] = cards
                    .iter()
                    .map(|(id, c)| {
                        let mut line = line(id, c);
                        if let Some(state) = c.listed {
                            line["state"] = json!(state);
                        }
                        line
                    })
                    .collect();
                (200, board.to_string())
            }
            ("GET", ["cards", id]) => (200, view(id, &cards[id]).to_string()),
            ("POST", ["cards", id, "force"]) => {
                if req.json()["form"] == "release" {
                    let id = id.to_string();
                    for (other, c) in cards.iter_mut() {
                        if c.subject == Some(id.as_str()) && *other != id {
                            c.state = "cancelled";
                        }
                    }
                    cards.get_mut(id.as_str()).unwrap().state = "planned";
                }
                let forced = json!({"opened": [], "repeated": false, "receipt": {"card": id,
                    "kind": "forced", "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
                    "generation": 2, "state": {"kind": "planned"}}});
                (200, forced.to_string())
            }
            ("POST", ["cards", id, "cancel"]) => (
                200,
                json!({"opened": [], "repeated": false, "receipt": {"kind": "cancelled", "cards": [id]}}).to_string(),
            ),
            ("POST", ["cards", id, "bugs"]) => (
                200,
                json!({"opened": [format!("{id}~bug~1")], "repeated": false,
                    "receipt": {"kind": "filed", "bug": format!("{id}~bug~1")}})
                .to_string(),
            ),
            _ => (404, problem("unknown_route", &path)),
        }
    })
}

struct Rig {
    dir: tempfile::TempDir,
    cards: Cards,
    api: StandIn,
}

impl Rig {
    fn new(cards: &[(&'static str, Card)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for scope in ["plan", "read", "admin"] {
            token(dir.path(), "demo", scope, None);
        }
        let cards: Cards = Arc::new(Mutex::new(cards.iter().cloned().collect()));
        let api = api(&cards);
        Self { dir, cards, api }
    }

    fn cm(&self, args: &[&str]) -> Output {
        let mut all = vec!["--epoch", "demo"];
        all.extend(args);
        cm(&self.api.url, self.dir.path(), &all)
    }

    fn cancel(&self, card: &str, dependents: &str) -> Output {
        self.cancel_for(card, dependents, "not needed")
    }

    fn cancel_for(&self, card: &str, dependents: &str, reason: &str) -> Output {
        let reason = format!("--reason={reason}");
        self.cm(&[
            "card",
            "cancel",
            "--card",
            card,
            &reason,
            "--dependents",
            dependents,
        ])
    }

    fn bug(&self, card: &str) -> Output {
        self.cm(&["card", "bug", "--card", card, "--reason", "broken"])
    }

    /// The writes sent, as `<card>/<verb>`.
    fn writes(&self) -> Vec<String> {
        self.api
            .writes()
            .iter()
            .map(|r| {
                r.path
                    .trim_start_matches("/v1/epochs/demo/cards/")
                    .to_owned()
            })
            .collect()
    }

    /// Runs each command line the refusal printed after its last line of cards.
    fn forced(&self, stderr: &str, verb: &str) -> Vec<Output> {
        stderr
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("cm force --card ") && l.contains(verb))
            .map(|l| {
                let words = shell_words(l.strip_prefix("cm ").unwrap());
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                cm(&self.api.url, self.dir.path(), &words)
            })
            .collect()
    }
}

/// `line` split as a shell splits single-quoted words.
fn shell_words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for c in line.chars() {
        match (c, quoted) {
            ('\'', _) => quoted = !quoted,
            (' ', false) => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            (c, _) => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn refusal(out: &Output) -> String {
    let (stdout, stderr) = text(out);
    assert!(!out.status.success(), "{stdout}{stderr}");
    assert!(
        stderr.contains("would end work in progress, so nothing was sent"),
        "{stderr}"
    );
    stderr
}

#[test]
fn a_cancel_of_a_card_being_built_is_refused_and_prints_the_force() {
    for (state, submissions) in [("working", 0), ("submitted", 1), ("planned", 1)] {
        let rig = Rig::new(&[("card-1", card(state, submissions))]);
        let stderr = refusal(&rig.cancel("card-1", "keep"));
        assert!(
            stderr.contains(&format!("  card-1: {state}")),
            "{state}: {stderr}"
        );
        assert!(
            stderr.contains(
                "cm force --card card-1 cancel --reason='not needed' --dependents keep --epoch demo"
            ),
            "{state}: {stderr}"
        );
        if state != "planned" {
            assert!(
                stderr.contains("claimed 2027-01-15 08:00 UTC"),
                "{state}: {stderr}"
            );
        }
        assert!(rig.writes().is_empty(), "{state}");
        // The forced way it printed works.
        let outs = rig.forced(&stderr, "cancel");
        assert_eq!(outs.len(), 1);
        assert!(outs[0].status.success(), "{:?}", text(&outs[0]));
        assert_eq!(rig.writes(), ["card-1/force"], "{state}");
    }
}

#[test]
fn a_cancel_of_a_card_never_submitted_goes_ahead_even_with_its_preflight_working() {
    let rig = Rig::new(&[
        ("card-1", card("planned", 0)),
        ("card-1~pre~1", gate("card-1", "working")),
    ]);
    let out = rig.cancel("card-1", "cancel");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.writes(), ["card-1/cancel"]);
}

#[test]
fn a_cancel_that_would_end_a_working_dependent_is_refused_naming_it() {
    let mut waiting = card("working", 0);
    waiting.waits_on = vec!["card-2"];
    let mut middle = card("planned", 0);
    middle.waits_on = vec!["card-1"];
    let rig = Rig::new(&[
        ("card-1", card("planned", 0)),
        ("card-2", middle),
        ("card-3", waiting),
    ]);
    let stderr = refusal(&rig.cancel("card-1", "cancel"));
    assert!(stderr.contains("  card-3: working"), "{stderr}");
    assert!(
        !stderr.contains("  card-1:") && !stderr.contains("  card-2:"),
        "{stderr}"
    );
    assert!(
        stderr.contains("cm force --card card-1 cancel --reason='not needed' --dependents cancel"),
        "{stderr}"
    );
    assert!(rig.writes().is_empty());
    // Keeping the dependents ends none of them, so it goes ahead.
    let out = rig.cancel("card-1", "keep");
    assert!(out.status.success(), "{:?}", text(&out));
}

#[test]
fn a_bug_on_a_working_card_is_refused_and_files_after_the_release_it_prints() {
    for submissions in [0, 1] {
        let rig = Rig::new(&[("card-1", card("working", submissions))]);
        let stderr = refusal(&rig.bug("card-1"));
        assert!(stderr.contains("  card-1: working"), "{stderr}");
        assert!(
            stderr.contains("cm force --card card-1 release --reason=broken --epoch demo"),
            "{stderr}"
        );
        assert!(rig.writes().is_empty());
        let outs = rig.forced(&stderr, "release");
        assert_eq!(outs.len(), 1);
        assert!(outs[0].status.success(), "{:?}", text(&outs[0]));
        let out = rig.bug("card-1");
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(rig.writes(), ["card-1/force", "card-1/bugs"]);
    }
}

#[test]
fn a_bug_on_a_submitted_card_with_its_review_working_is_refused_naming_the_review() {
    let rig = Rig::new(&[
        ("card-1", card("submitted", 1)),
        ("card-1~review~1", gate("card-1", "working")),
    ]);
    let stderr = refusal(&rig.bug("card-1"));
    assert!(stderr.contains("  card-1~review~1: working"), "{stderr}");
    assert!(!stderr.contains("  card-1: "), "{stderr}");
    assert!(rig.writes().is_empty());
    // After the subject's forced release the service shows it planned, its gates cancelled.
    let release = [
        "--epoch", "demo", "force", "--card", "card-1", "release", "--reason", "r",
    ];
    let out = cm(&rig.api.url, rig.dir.path(), &release);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        rig.cards.lock().unwrap()["card-1~review~1"].state,
        "cancelled"
    );
    let out = rig.bug("card-1");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.writes(), ["card-1/force", "card-1/bugs"]);
}

#[test]
fn a_bug_on_a_card_never_submitted_with_its_preflight_working_prints_the_preflights_release() {
    let rig = Rig::new(&[
        ("card-1", card("planned", 0)),
        ("card-1~pre~1", gate("card-1", "working")),
        ("card-1~bug~1", gate("card-1", "working")),
    ]);
    let stderr = refusal(&rig.bug("card-1"));
    assert!(stderr.contains("  card-1~pre~1: working"), "{stderr}");
    assert!(!stderr.contains("card-1~bug~1"), "{stderr}");
    assert!(
        stderr.contains("cm force --card card-1~pre~1 release --reason=broken --epoch demo"),
        "{stderr}"
    );
    assert!(rig.writes().is_empty());
    let outs = rig.forced(&stderr, "release");
    assert_eq!(outs.len(), 1);
    assert!(outs[0].status.success(), "{:?}", text(&outs[0]));
    let out = rig.bug("card-1");
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.writes(), ["card-1~pre~1/force", "card-1/bugs"]);
}

#[test]
fn a_bug_on_a_card_with_nothing_working_files_as_before() {
    for submissions in [1, 0] {
        let rig = Rig::new(&[
            ("card-1", card("planned", submissions)),
            ("card-1~review~1", gate("card-1", "planned")),
        ]);
        let out = rig.bug("card-1");
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(rig.writes(), ["card-1/bugs"]);
    }
}

#[test]
fn a_forced_cancel_of_a_working_card_still_cancels_it() {
    let rig = Rig::new(&[("card-1", card("working", 1))]);
    let args = [
        "force",
        "--card",
        "card-1",
        "cancel",
        "--reason",
        "r",
        "--dependents",
        "keep",
    ];
    let out = rig.cm(&args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(rig.writes(), ["card-1/force"]);
}

#[test]
fn a_bug_on_a_bug_card_counts_the_gates_on_it_and_a_tilde_bug_name_is_no_bug_card() {
    // A review of a bug card's result is a gate of the bug card, though its id holds ~bug~.
    let rig = Rig::new(&[
        ("x~bug~1", card("submitted", 1)),
        ("x~bug~1~review~1", gate("x~bug~1", "working")),
    ]);
    let stderr = refusal(&rig.bug("x~bug~1"));
    assert!(stderr.contains("  x~bug~1~review~1: working"), "{stderr}");
    assert!(rig.writes().is_empty());
    // A work card whose name holds ~bug~ is not a bug card: its working preflight counts.
    let rig = Rig::new(&[
        ("fix~bug~report", card("planned", 0)),
        ("fix~bug~report~pre~1", gate("fix~bug~report", "working")),
    ]);
    let stderr = refusal(&rig.bug("fix~bug~report"));
    assert!(
        stderr.contains("  fix~bug~report~pre~1: working"),
        "{stderr}"
    );
    assert!(rig.writes().is_empty());
}

#[test]
fn a_claim_the_board_shows_and_the_cards_view_does_not_yet_is_working() {
    let mut newer = card("planned", 0);
    newer.listed = Some("working");
    let rig = Rig::new(&[("card-1", newer.clone())]);
    let stderr = refusal(&rig.bug("card-1"));
    assert!(stderr.contains("  card-1: working"), "{stderr}");
    let stderr = refusal(&rig.cancel("card-1", "keep"));
    assert!(stderr.contains("  card-1: working"), "{stderr}");
    assert!(rig.writes().is_empty());
}

#[test]
fn a_reason_that_opens_with_a_dash_stays_one_argument_in_the_printed_commands() {
    let rig = Rig::new(&[("card-1", card("working", 1))]);
    let stderr = refusal(&rig.cancel_for("card-1", "keep", "-break"));
    assert!(
        stderr.contains("cancel --reason=-break --dependents keep"),
        "{stderr}"
    );
    let outs = rig.forced(&stderr, "cancel");
    assert_eq!(outs.len(), 1);
    assert!(outs[0].status.success(), "{:?}", text(&outs[0]));
    let out = rig.cm(&["card", "bug", "--card", "card-1", "--reason=-break"]);
    let stderr = refusal(&out);
    assert!(
        stderr.contains("release --reason=-break --epoch demo"),
        "{stderr}"
    );
    assert!(
        stderr.contains("cm card bug --card card-1 --reason=-break"),
        "{stderr}"
    );
}
