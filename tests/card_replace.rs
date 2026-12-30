//! `cm card create --replaces`: one request puts a new card in the place of planned ones. Runs
//! against a stand-in that keeps each card's pin, state, seat and waits, takes the request whole
//! or not at all, and answers the same request again with its first receipt.

#![allow(clippy::disallowed_methods)]

mod common;

use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{Value, json};

/// 14:03 UTC on a day in 2027.
const CLAIMED: u64 = 1_800_021_780;
const REASON: &str = "one change does both";

#[derive(Clone)]
struct Card {
    id: String,
    state: &'static str,
    position: u64,
    /// The commit its file is pinned at.
    at: String,
    waits: Vec<String>,
    bug: bool,
    replaces: Vec<Value>,
    by: Option<String>,
}

fn card(id: &str, position: u64) -> Card {
    Card {
        id: id.to_owned(),
        state: "planned",
        position,
        at: "1".repeat(40),
        waits: Vec::new(),
        bug: false,
        replaces: Vec::new(),
        by: None,
    }
}

impl Card {
    fn pin(&self) -> Value {
        json!({"reference": format!("cmrn:demo:card/{}@{}", self.id, self.at), "hash": "00"})
    }

    fn line(&self) -> Value {
        let waits = self.waits.iter();
        let waits: Vec<Value> = waits.map(|w| json!({"card": w, "lane": "build"})).collect();
        json!({"card": self.id, "lane": "build", "stale": [], "state": self.state,
            "waits_on": waits})
    }

    fn view(&self) -> Value {
        let role = match self.bug {
            true => json!({"kind": "bug", "why": "hand"}),
            false => json!({"kind": "work", "file": self.pin(), "pin": 1, "moves": 0,
                "commits": [], "relies_on": []}),
        };
        let mut history = Vec::new();
        let standing = match self.state {
            "working" => {
                history.push(
                    json!({"seq": 4, "at": CLAIMED, "actor": "w", "verb": "claim",
                    "event": {"verb": "claim", "lane": "build", "launch": "launch-1"},
                    "receipt": {"kind": "claimed", "card": self.id, "generation": 1}}),
                );
                json!({"kind": "working", "generation": 1, "cut": false, "launch": "launch-1"})
            }
            "cancelled" => match &self.by {
                Some(by) => json!({"kind": "cancelled", "superseded": {"by": by,
                    "reason": REASON, "actor": "planner", "at": 1}}),
                None => json!({"kind": "cancelled"}),
            },
            _ => json!({"kind": "planned"}),
        };
        let mut detail = json!({
            "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
            "edits": 0, "generation": 1, "notes": [], "role": role, "submissions": 0,
            "seat": {"band": "work", "position": self.position}, "standing": standing});
        if !self.replaces.is_empty() {
            detail["replaces"] = json!({"cards": self.replaces, "reason": REASON,
                "actor": "planner", "at": 1});
        }
        json!({"line": self.line(), "lineage": "l-1", "history": history, "detail": detail})
    }
}

/// What happens to the epoch as the API takes the request.
#[derive(Clone, Copy, PartialEq)]
enum Then {
    Nothing,
    /// A worker claims this card first.
    Claimed(&'static str),
    /// This card is re-pinned first.
    Repinned(&'static str),
    /// It is refused with this code and sentence.
    Refused(&'static str, &'static str),
    /// It is taken, and its reply is lost.
    Lost,
    /// It is taken, and the board fails from then on.
    BoardDown,
    /// The queue refuses the read after registration.
    QueueDown,
    /// An earlier card leaves and the new card starts between the board and queue reads.
    ClaimedDuringPlacement,
    /// Review returns an earlier submitted card for fixes after the board read.
    FixDuringPlacement,
}

struct World {
    cards: Vec<Card>,
    then: Then,
    /// The first request taken, and its receipt.
    taken: Option<(Value, Value)>,
}

impl World {
    fn get(&mut self, id: &str) -> Option<&mut Card> {
        self.cards.iter_mut().find(|c| c.id == id)
    }

    fn supersede(&mut self, id: &str, body: &Value) -> (u16, String) {
        let written = |repeated: bool, receipt: &Value| {
            let opened = match repeated {
                true => json!([]),
                false => json!([format!("{id}~pre~1")]),
            };
            let body = json!({"repeated": repeated, "receipt": receipt, "opened": opened});
            (200, body.to_string())
        };
        if let Some((first, receipt)) = &self.taken {
            return match first == body {
                true => written(true, receipt),
                false => (409, problem("key_reused", "another request made this card")),
            };
        }
        match self.then {
            Then::Claimed(card) => self.get(card).unwrap().state = "working",
            Then::Repinned(card) => self.get(card).unwrap().at = "2".repeat(40),
            Then::Refused(code, sentence) => return (409, problem(code, sentence)),
            Then::Nothing
            | Then::Lost
            | Then::BoardDown
            | Then::QueueDown
            | Then::ClaimedDuringPlacement
            | Then::FixDuringPlacement => {}
        }
        let pins = body["replaces"].as_array().unwrap().clone();
        let (mut old, mut position) = (Vec::new(), u64::MAX);
        for pin in &pins {
            let reference = pin["reference"].as_str().unwrap();
            let name = reference.strip_prefix("cmrn:demo:card/").unwrap();
            let name = name.split_once('@').unwrap().0.to_owned();
            let held = self.get(&name).unwrap();
            if held.state != "planned" {
                return (
                    409,
                    problem("not_planned", &format!("{name} is not planned")),
                );
            }
            if held.pin() != *pin {
                return (
                    409,
                    problem("pin_changed", &format!("{name} has another file")),
                );
            }
            position = position.min(held.position);
            old.push(name);
        }
        let mut waiting = Vec::new();
        for card in &mut self.cards {
            if old.contains(&card.id) {
                card.state = "cancelled";
                card.by = Some(id.to_owned());
            }
            if card.waits.iter().any(|w| old.contains(w)) {
                card.waits.retain(|w| !old.contains(w));
                card.waits.push(id.to_owned());
                waiting.push(card.id.clone());
            }
        }
        self.cards.push(Card {
            at: body["file"]["commit"].as_str().unwrap().to_owned(),
            replaces: pins.clone(),
            ..card(id, position)
        });
        let receipt = json!({"kind": "superseded", "card": id, "replaced": pins,
            "waiting": waiting});
        self.taken = Some((body.clone(), receipt.clone()));
        written(false, &receipt)
    }

    fn answer(&mut self, req: &Request) -> Reply<String> {
        let path = req.path.split('?').next().unwrap().to_owned();
        let parts: Vec<&str> = path
            .trim_start_matches("/v1/epochs/demo/")
            .split('/')
            .collect();
        match (req.method.as_str(), parts.as_slice()) {
            ("GET", ["board"]) if self.then == Then::BoardDown && self.taken.is_some() => {
                (503, problem("store", "the store is down")).into()
            }
            ("GET", ["board"]) => {
                let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
                let live = self.cards.iter().filter(|c| c.state != "cancelled");
                board["cards"] = live.map(Card::line).collect();
                (200, board.to_string()).into()
            }
            ("GET", ["lanes", "build", "queue"]) => {
                match self.then {
                    Then::QueueDown => {
                        return (409, problem("no_such_lane", "the lane is gone")).into();
                    }
                    Then::ClaimedDuringPlacement => {
                        self.get("early").unwrap().state = "cancelled";
                        self.get("card-c").unwrap().state = "working";
                    }
                    Then::FixDuringPlacement => self.get("early").unwrap().state = "planned",
                    _ => {}
                }
                let live = self.cards.iter().filter(|c| c.state != "cancelled");
                let rows: Vec<_> = live
                    .zip(1..)
                    .map(|(c, position)| {
                        json!({"card": c.id.to_ascii_uppercase(), "position": position,
                        "claimable": c.waits.is_empty(), "seat": c.view()["detail"]["seat"]})
                    })
                    .collect();
                (200, json!({"lane":"build", "cards":rows}).to_string()).into()
            }
            ("GET", ["cards", id]) => match self.get(id) {
                Some(card) => (200, card.view().to_string()).into(),
                None => (404, problem("no_such_card", "no such card")).into(),
            },
            // The line `--follows` counts refusals on: one version, never refused.
            ("GET", ["cards", id, "line"]) => {
                let version = json!({"card": id, "seq": 1, "version": 1, "lane": "build",
                    "state": "planned", "refusals": []});
                let line = json!({"line": id, "cards": [version], "answers": [],
                    "refusals_since": []});
                (200, line.to_string()).into()
            }
            ("GET", ["events"]) => {
                let events = json!({"lineage": "l-1", "page": "all", "entries": []});
                (200, events.to_string()).into()
            }
            ("POST", ["cards", id, "supersede"]) => {
                let first = self.taken.is_none();
                let answer = self.supersede(id, &req.json());
                match self.then == Then::Lost && first {
                    true => Reply::Disconnect,
                    false => answer.into(),
                }
            }
            _ => (404, problem("no_path", &path)).into(),
        }
    }
}

fn sha256(text: &str) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

struct Rig {
    dir: tempfile::TempDir,
    work: PathBuf,
    world: Arc<Mutex<World>>,
    api: StandIn,
}

const BOTH: &str = "+++\nname = \"cmrn:demo:card/card-c\"\ntitle = \"x\"\n+++\n\nbody\n";

impl Rig {
    /// `early`, then `card-a`, `card-b` and `later` in line on `build`, `later` waiting on
    /// `card-b`; and `cards/card-c.md`, not yet on main.
    fn new(then: Then) -> Self {
        let mut later = card("later", 4);
        later.waits = vec!["card-b".to_owned()];
        Self::with(
            then,
            vec![
                card("early", 1),
                card("card-a", 2),
                card("card-b", 3),
                later,
            ],
        )
    }

    fn with(then: Then, cards: Vec<Card>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(dir.path(), &[("cards/card-a.md", "a\n")]);
        std::fs::write(work.join("cards/card-c.md"), BOTH).unwrap();
        for scope in ["plan", "read"] {
            token(&dir.path().join("tokens"), "demo", scope, None);
        }
        let world = Arc::new(Mutex::new(World {
            cards,
            then,
            taken: None,
        }));
        let kept = world.clone();
        let api = StandIn::start_with(move |req, _| kept.lock().unwrap().answer(req));
        Self {
            dir,
            work,
            world,
            api,
        }
    }

    fn cm(&self, args: &[&str]) -> Output {
        let args = [&["--epoch", "demo"], args].concat();
        cm(&self.api.url, &self.dir.path().join("tokens"), &args)
    }

    /// `cm card create` of `card-c` with `more`.
    fn create(&self, more: &[&str]) -> Output {
        let file = self.work.join("cards/card-c.md");
        let args = ["card", "create", "--lane", "build", "--new-line", "--file"];
        self.cm(&[&args[..], &[file.to_str().unwrap()], more].concat())
    }

    /// As `create`, in the place of `card-a` and `card-b`.
    fn both(&self) -> Output {
        self.create(&[
            "--replaces",
            "card-a",
            "--replaces",
            "card-b",
            "--reason",
            REASON,
        ])
    }

    fn main(&self) -> String {
        sh(&self.dir.path().join("origin.git"), &["rev-parse", "main"])
    }

    fn state(&self, id: &str) -> &'static str {
        self.world.lock().unwrap().get(id).unwrap().state
    }

    /// The writes sent, as `<method> <path>`.
    fn writes(&self) -> Vec<String> {
        let writes = self.api.writes();
        writes
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect()
    }
}

const SENT: &str = "POST /v1/epochs/demo/cards/card-c/supersede";

fn refused(out: &Output) -> String {
    let (stdout, stderr) = text(out);
    assert!(!out.status.success(), "{stdout}{stderr}");
    assert_eq!(stdout, "");
    stderr
}

fn printed(out: &Output) -> String {
    let (stdout, stderr) = text(out);
    assert!(out.status.success(), "{stdout}{stderr}");
    assert_eq!(stderr, "");
    stdout
}

/// What `both` prints in the epoch of [`Rig::new`].
fn made() -> String {
    let at = "1".repeat(40);
    format!(
        "card-c is registered on build, number 2 in line\n\
         it replaced card-a, whose file was at {at}\n\
         it replaced card-b, whose file was at {at}\n\
         now waiting on card-c: later\n"
    )
}

#[test]
fn two_planned_cards_are_replaced_in_one_request() {
    let rig = Rig::new(Then::Nothing);
    assert_eq!(printed(&rig.both()), made());
    assert!(
        sh(&rig.work, &["log", "-1", "--format=%B", &rig.main()])
            .ends_with("Cm-Registration: explicit")
    );
    assert_eq!(rig.writes(), [SENT]);
    let at = "1".repeat(40);
    assert_eq!(
        rig.api.writes()[0].json(),
        json!({"lane": "build", "reason": REASON,
            "file": {"path": "cards/card-c.md", "commit": rig.main(), "text": BOTH,
                "hash": sha256(BOTH)},
            "replaces": [
                {"reference": format!("cmrn:demo:card/card-a@{at}"), "hash": "00"},
                {"reference": format!("cmrn:demo:card/card-b@{at}"), "hash": "00"}]})
    );
}

#[test]
fn placement_reads_the_queue_once_regardless_of_how_many_cards_follow() {
    for later in [10, 100] {
        let rig = Rig::new(Then::Nothing);
        rig.world
            .lock()
            .unwrap()
            .cards
            .extend((1..later).map(|i| card(&format!("later-{i}"), 4 + i)));
        assert_eq!(printed(&rig.both()), made());
        assert_eq!(rig.writes(), [SENT]);
        let requests = rig.api.requests();
        let write = requests.iter().position(|r| r.method == "POST").unwrap();
        let reads = &requests[write + 1..];
        assert!(reads[0].path.ends_with("/cards/card-c"));
        assert!(board_read(&reads[1]));
        assert_eq!(reads.len(), 3, "{later} later cards");
        assert!(reads[2].path.ends_with("/lanes/build/queue"));
    }
}

#[test]
fn a_missing_peer_refreshes_the_new_cards_state_without_replacing_again() {
    let rig = Rig::new(Then::ClaimedDuringPlacement);
    let out = printed(&rig.both());
    assert!(
        out.starts_with("card-c is registered on build: working\n"),
        "{out}"
    );
    assert_eq!(rig.writes(), [SENT]);
}

#[test]
fn placement_counts_a_peer_returned_for_fixes_without_replacing_again() {
    let rig = Rig::new(Then::FixDuringPlacement);
    rig.world.lock().unwrap().get("early").unwrap().state = "submitted";
    assert_eq!(printed(&rig.both()), made());
    assert_eq!(rig.writes(), [SENT]);
}

#[test]
fn a_refused_queue_read_keeps_the_receipt_and_reports_the_cause() {
    let rig = Rig::new(Then::QueueDown);
    let out = rig.create(&["--json", "--replaces", "card-b", "--reason", REASON]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(said["receipt"]["card"], "card-c");
    assert_eq!(said["place"], Value::Null);
    assert_eq!(
        text(&out).1,
        "cm: card-c is registered, and its place in line can't be read: refused no_such_lane: the lane is gone\n"
    );
    assert_eq!(rig.writes(), [SENT]);
}

#[test]
fn as_json_the_answer_has_the_receipt_and_the_place_in_line() {
    let rig = Rig::new(Then::Nothing);
    let args = ["--json", "--replaces", "card-b", "--reason", REASON];
    let out: Value = serde_json::from_str(&printed(&rig.create(&args))).unwrap();
    assert_eq!(out["receipt"]["card"], "card-c");
    assert_eq!(out["receipt"]["waiting"], json!(["later"]));
    assert_eq!(out["repeated"], false);
    let place = json!({"lane": "build", "state": "planned", "ahead": ["early", "card-a"]});
    assert_eq!(out["place"], place);
}

#[test]
fn one_card_is_replaced_and_what_waited_on_it_waits_on_the_new_one() {
    let rig = Rig::new(Then::Nothing);
    let out = printed(&rig.create(&["--replaces", "card-b", "--reason", REASON]));
    assert!(
        out.contains("card-c is registered on build, number 3 in line\n"),
        "{out}"
    );
    assert!(out.contains("now waiting on card-c: later\n"), "{out}");
    assert!(!out.contains("card-a"), "{out}");
    // The first in line, which nothing waited on.
    let rig = Rig::new(Then::Nothing);
    let out = printed(&rig.create(&["--replaces", "early", "--reason", REASON]));
    assert!(
        out.contains("card-c is registered on build, first in line\n"),
        "{out}"
    );
    assert!(
        out.contains("no card waited on what it replaced\n"),
        "{out}"
    );
}

#[test]
fn without_a_reason_nothing_is_read_or_sent() {
    let rig = Rig::new(Then::Nothing);
    let before = rig.main();
    for more in [
        &["--replaces", "card-a"][..],
        &["--replaces", "card-a", "--reason", " "],
    ] {
        let stderr = refused(&rig.create(more));
        assert!(stderr.contains("Add --reason \"…\""), "{stderr}");
    }
    // And a reason for no replacement is a mistake too.
    let stderr = refused(&rig.create(&["--reason", REASON]));
    assert!(stderr.contains("--replaces <CARD>"), "{stderr}");
    assert!(rig.api.requests().is_empty());
    assert_eq!(rig.main(), before);
}

/// Replacing cards doesn't itself join their line.
#[test]
fn a_replacement_starts_a_line_unless_it_follows_a_card() {
    for follows in [None, Some("card-a")] {
        let rig = Rig::new(Then::Nothing);
        let file = rig.work.join("cards/card-c.md");
        let mut args = vec![
            "card",
            "create",
            "--lane",
            "build",
            "--file",
            file.to_str().unwrap(),
            "--replaces",
            "card-a",
            "--reason",
            REASON,
        ];
        if let Some(id) = follows {
            args.extend(["--follows", id]);
        }
        printed(&rig.cm(&args));
        assert_eq!(rig.writes(), [SENT]);
        assert_eq!(rig.api.writes()[0].json()["follows"].as_str(), follows);
    }
}

/// Every named card that can't be replaced is said at once, and nothing is pushed.
#[test]
fn a_named_card_a_worker_has_is_refused_before_anything_is_written() {
    let mut worked = card("card-a", 1);
    worked.state = "working";
    let mut bug = card("card-b~bug~1", 3);
    bug.bug = true;
    let rig = Rig::with(Then::Nothing, vec![worked, card("card-b", 2), bug]);
    let before = rig.main();
    let mut args = vec!["--reason", REASON];
    for name in ["card-a", "card-b", "card-b~bug~1", "card-x"] {
        args.extend(["--replaces", name]);
    }
    assert_eq!(
        refused(&rig.create(&args)),
        "cm: card-a is being built (claimed 14:03Z by build). Wait for it, or leave it out of --replaces\n\
         card-b~bug~1 is not a work card: only a waiting work card is replaced. Leave it out of --replaces\n\
         card-x can't be read: refused no_such_card: no such card\n\
         Nothing was pushed or registered, and no card changed\n"
    );
    assert!(rig.writes().is_empty());
    assert_eq!(rig.main(), before);
}

/// What the API's refusal is followed by: the new file was pushed, and no card changed.
fn held(rig: &Rig) -> String {
    format!(
        "No card changed. origin's main holds cards/card-c.md at {}. To register it as it is, run \
         the same command again. To change it, commit the new version with --trailer \
         'Cm-Registration: explicit', push to main and give that commit with --at\n",
        rig.main()
    )
}

#[test]
fn a_card_claimed_after_the_read_is_named_with_its_claim() {
    let rig = Rig::new(Then::Claimed("card-a"));
    assert_eq!(
        refused(&rig.both()),
        format!(
            "cm: card-a is being built (claimed 14:03Z by build). Wait for it, or leave it out of --replaces\n\
             refused not_planned: card-a is not planned\n{}",
            held(&rig)
        )
    );
    assert_eq!(rig.writes(), [SENT]);
    assert_eq!(rig.state("card-b"), "planned");
}

/// The command the refusal prints runs, and so does the create after it.
#[test]
fn a_card_that_changed_since_it_was_read_is_named_and_the_way_on_works() {
    let rig = Rig::new(Then::Repinned("card-b"));
    assert_eq!(
        refused(&rig.both()),
        format!(
            "cm: card-b moved to a newer file. Read it with cm card show --card card-b, then run this again\n\
             refused pin_changed: card-b has another file\n{}",
            held(&rig)
        )
    );
    assert_eq!(rig.writes(), [SENT]);
    let pushed = rig.main();
    printed(&rig.cm(&["card", "show", "--card", "card-b"]));
    let out = printed(&rig.both());
    let newer = format!("it replaced card-b, whose file was at {}\n", "2".repeat(40));
    assert!(out.contains(&newer), "{out}");
    assert_eq!(rig.main(), pushed);
}

#[test]
fn any_other_refusal_is_the_apis_own_sentence() {
    let sentence = "card-a has a bug card on it, card-b is in another repository";
    let rig = Rig::new(Then::Refused("unsettled", sentence));
    assert_eq!(
        refused(&rig.both()),
        format!("cm: refused unsettled: {sentence}\n{}", held(&rig))
    );
    assert_eq!(rig.writes(), [SENT]);
}

#[test]
fn a_file_corrected_after_a_refusal_goes_in_at_its_commit() {
    let rig = Rig::new(Then::Refused(
        "other_repo",
        "card-a is in another repository",
    ));
    refused(&rig.both());
    rig.world.lock().unwrap().then = Then::Nothing;
    let better = BOTH.replace("body", "better");
    let at = commit(
        &rig.work,
        &[("cards/card-c.md", &better)],
        "correct it\n\nCm-Registration: explicit",
    );
    let more = ["--at", &at, "--replaces", "card-a", "--reason", REASON];
    printed(&rig.create(&more));
    let sent = rig.api.writes().pop().unwrap().json();
    assert_eq!(sent["file"]["commit"], at.as_str());
    assert_eq!(sent["file"]["text"], better.as_str());
}

#[test]
fn a_lost_reply_and_the_same_command_again_make_one_card() {
    let rig = Rig::new(Then::Lost);
    let stderr = refused(&rig.both());
    assert!(
        stderr.contains("Whether card-c was registered is not known. Run the same command again"),
        "{stderr}"
    );
    let pushed = rig.main();
    // The old cards read as replaced by now, and that refuses nothing.
    assert_eq!(rig.state("card-a"), "cancelled");
    assert_eq!(printed(&rig.both()), made());
    assert_eq!(rig.main(), pushed);
    assert_eq!(rig.writes(), [SENT, SENT]);
    let sent = rig.api.writes();
    assert_eq!(sent[0].json(), sent[1].json());
    let cards = rig.world.lock().unwrap().cards.clone();
    assert_eq!(cards.iter().filter(|c| c.id == "card-c").count(), 1);
}

#[test]
fn a_repeat_after_the_new_card_was_claimed_says_its_state() {
    let rig = Rig::new(Then::Lost);
    refused(&rig.both());
    rig.world.lock().unwrap().get("card-c").unwrap().state = "working";
    let out = printed(&rig.both());
    assert!(
        out.starts_with("card-c is registered on build: working\n"),
        "{out}"
    );
}

#[test]
fn a_place_in_line_that_cannot_be_read_fails_nothing() {
    let rig = Rig::new(Then::BoardDown);
    let out = rig.both();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.starts_with("card-c is registered\nit replaced card-a"),
        "{stdout}"
    );
    assert!(
        stderr.contains("its place in line can't be read: "),
        "{stderr}"
    );
}

#[test]
fn card_show_names_the_cards_from_both_sides() {
    let rig = Rig::new(Then::Nothing);
    printed(&rig.both());
    let show = |card: &str| printed(&rig.cm(&["card", "show", "--card", card]));
    let new = show("card-c");
    assert!(
        new.starts_with("card-c on build: planned, replaced card-a and card-b\n"),
        "{new}"
    );
    for old in ["card-a", "card-b"] {
        let shown = show(old);
        let wanted = format!("{old} on build: cancelled, replaced by card-c\n");
        assert!(shown.starts_with(&wanted), "{shown}");
    }
    let json = |card: &str| -> Value {
        serde_json::from_str(&printed(
            &rig.cm(&["--json", "card", "show", "--card", card]),
        ))
        .unwrap()
    };
    let cards = &json("card-c")["detail"]["replaces"]["cards"];
    let named = |n: usize| cards[n]["reference"].as_str().unwrap().to_owned();
    assert!(named(0).starts_with("cmrn:demo:card/card-a@"), "{cards}");
    assert!(named(1).starts_with("cmrn:demo:card/card-b@"), "{cards}");
    assert_eq!(
        json("card-a")["detail"]["standing"]["superseded"]["by"],
        "card-c"
    );
}

#[test]
fn the_help_says_when_replacing_helps_and_what_it_costs() {
    let out = cm_command()
        .args(["card", "create", "--help"])
        .output()
        .unwrap();
    let help = printed(&out);
    let words = help.split_whitespace().collect::<Vec<_>>().join(" ");
    for said in [
        "One write, so no agent can claim an old card in between. The new card starts again at \
         preflight and takes the place in line of the earliest card it replaces. The old cards \
         keep their files and history.",
        "Each card must be waiting, never claimed, with no bug card on it, and in the new card's \
         repository.",
        "--replaces topic --replaces other --reason \"one change does both\"",
    ] {
        assert!(words.contains(said), "{help}");
    }
}
