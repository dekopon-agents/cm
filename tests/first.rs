//! `cm card first` against a stand-in that keeps each card's seat and applies each swap
//! as the API does: between two waiting work cards on one lane, and only for the moved
//! card's count of edits as it was read.

#![allow(clippy::disallowed_methods)]

mod common;

use std::sync::{Arc, Mutex};

use common::*;
use serde_json::{Value, json};

#[derive(Clone)]
struct Card {
    id: &'static str,
    lane: &'static str,
    position: u64,
    state: &'static str,
    archived: bool,
    bug: bool,
    relies: Vec<&'static str>,
    edits: u32,
}

fn card(id: &'static str, lane: &'static str, position: u64, state: &'static str) -> Card {
    Card {
        id,
        lane,
        position,
        state,
        archived: false,
        bug: false,
        relies: Vec::new(),
        edits: 0,
    }
}

fn view(c: &Card) -> Value {
    let role = match c.bug {
        true => json!({"kind": "bug", "why": "hand"}),
        false => {
            json!({"kind": "work", "file": {"reference": format!("cmrn:demo:card/{}@0", c.id), "hash": "00"},
            "pin": 1, "moves": 0, "commits": [],
            "relies_on": c.relies.iter().map(|r| json!({"reference": format!("cmrn:demo:card/{r}@{}", "1".repeat(40)), "hash": "00"})).collect::<Vec<_>>()})
        }
    };
    let standing = match c.state {
        "working" => {
            json!({"kind": "working", "claim": "claim-1", "cut": false, "generation": 1, "launch": "launch-1"})
        }
        "shipped" => json!({"kind": "done", "submission": {"adopts": []}}),
        _ => json!({"kind": "planned"}),
    };
    let mut seen = json!({"detail": {"counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
        "edits": c.edits, "generation": 1, "notes": [], "role": role,
        "seat": {"band": if c.bug { "bug" } else { "work" }, "position": c.position},
        "standing": standing, "submissions": 0},
        "history": [],
        "line": {"card": c.id, "lane": c.lane, "stale": [], "state": c.state, "waits_on": []},
        "lineage": "l-1"});
    if c.archived {
        seen["line"]["archived"] = json!({"at": 42, "actor": "planner", "reason": "done"});
    }
    seen
}

/// Serves `cards`. After the first swap it applies, the card `claim` names is claimed.
fn api(cards: Vec<Card>, claim: Option<&'static str>) -> (StandIn, Arc<Mutex<Vec<Card>>>) {
    let kept = Arc::new(Mutex::new(cards));
    let cards = kept.clone();
    let api = StandIn::start(move |req, _| {
        let mut cards = cards.lock().unwrap();
        let path = req.path.strip_prefix("/v1/epochs/demo/").unwrap();
        if path.starts_with("board") {
            let line = json!({"input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0, "unknown": 0});
            // Shipped cards leave the board; the rest come by name, not by seat.
            let mut live: Vec<&Card> = cards.iter().filter(|c| c.state != "shipped").collect();
            live.sort_by_key(|c| c.id);
            let lines: Vec<Value> = live.iter().map(|c| view(c)["line"].clone()).collect();
            return (200, json!({"cards": lines, "lanes": [], "forces": 0, "preflight_rejections": 0,
                "costs": {"work": line, "gate": line, "preflight": line, "triage": line, "waste": line}})
                .to_string());
        }
        let path = path.strip_prefix("cards/").unwrap();
        let Some(moved) = path.strip_suffix("/edit") else {
            let c = cards.iter().find(|c| c.id == path).unwrap();
            return (200, view(c).to_string());
        };
        let body = req.json();
        let other = body["card"].as_str().unwrap();
        let (i, j) = (
            cards.iter().position(|c| c.id == moved).unwrap(),
            cards.iter().position(|c| c.id == other).unwrap(),
        );
        if cards[j].state != "planned" {
            return (409, problem("not_planned", "the other card has started"));
        }
        if body["edits"] != cards[i].edits || cards[i].lane != cards[j].lane {
            return (409, problem("stale_edit", "edited since it was read"));
        }
        let (a, b) = (cards[i].position, cards[j].position);
        (cards[i].position, cards[j].position) = (b, a);
        cards[i].edits += 1;
        if let Some(c) = cards.iter_mut().find(|c| Some(c.id) == claim) {
            c.state = "working";
        }
        (
            200,
            json!({"repeated": false, "receipt": {"kind": "edited", "card": moved}, "opened": []})
                .to_string(),
        )
    });
    (api, kept)
}

/// Four waiting cards on `lane-a`, one being worked there, and one waiting on `lane-b`
/// seated before them all.
fn four() -> Vec<Card> {
    vec![
        card("c1", "lane-a", 2, "planned"),
        card("c2", "lane-a", 3, "planned"),
        card("c3", "lane-a", 5, "planned"),
        card("c4", "lane-a", 7, "planned"),
        card("w", "lane-a", 1, "working"),
        card("elsewhere", "lane-b", 1, "planned"),
    ]
}

/// The waiting cards on `lane` in seat order.
fn order(cards: &Mutex<Vec<Card>>, lane: &str) -> Vec<&'static str> {
    let mut on: Vec<Card> = cards
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.lane == lane && c.state == "planned")
        .cloned()
        .collect();
    on.sort_by_key(|c| c.position);
    on.iter().map(|c| c.id).collect()
}

fn first(api: &StandIn, more: &[&str]) -> (std::process::Output, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    token(dir.path(), "demo", "plan", None);
    let mut args = vec!["--epoch", "demo", "card", "first"];
    args.extend(more);
    (cm(&api.url, dir.path(), &args), dir)
}

fn edits(api: &StandIn) -> Vec<Value> {
    api.requests()
        .iter()
        .filter(|r| r.method == "POST")
        .map(|r| r.json())
        .collect()
}

#[test]
fn the_fourth_of_four_waiting_cards_goes_first_and_the_others_keep_their_order() {
    let (api, cards) = api(four(), None);
    let (out, _dir) = first(&api, &["--json", "--card", "c4"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(order(&cards, "lane-a"), ["c4", "c1", "c2", "c3"]);
    assert_eq!(order(&cards, "lane-b"), ["elsewhere"]);
    let said: Value = serde_json::from_str(&text(&out).0).unwrap();
    assert_eq!(
        said,
        json!({"card": "c4", "lane": "lane-a", "dry_run": false,
            "passed": ["c1", "c2", "c3"], "working": ["w"], "relies_on": []})
    );
    let swaps: Vec<(Value, Value)> = edits(&api)
        .iter()
        .map(|e| (e["card"].clone(), e["edits"].clone()))
        .collect();
    assert_eq!(
        swaps,
        [
            (json!("c3"), json!(0)),
            (json!("c2"), json!(1)),
            (json!("c1"), json!(2))
        ]
    );
}

#[test]
fn a_dry_run_says_the_same_and_sends_no_write() {
    let (api, cards) = api(four(), None);
    let (out, _dir) = first(&api, &["--card", "c4", "--dry-run"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "c4 would go first on lane-a, passing c1 c2 c3\n\
         being worked on lane-a now: w\n\
         it relies on no card that has not shipped\n"
    );
    assert!(edits(&api).is_empty());
    assert!(api.requests().iter().all(|r| r.method == "GET"));
    assert_eq!(order(&cards, "lane-a"), ["c1", "c2", "c3", "c4"]);
}

#[test]
fn an_archived_shipment_does_not_hold_up_card_first() {
    let mut cards = four();
    cards[3].relies.push("done");
    let mut shipped = card("done", "lane-b", 3, "shipped");
    shipped.archived = true;
    cards.push(shipped);
    let (api, cards) = api(cards, None);
    let (out, _dir) = first(&api, &["--json", "--card", "c4"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(order(&cards, "lane-a"), ["c4", "c1", "c2", "c3"]);
    let said: Value = serde_json::from_str(&text(&out).0).unwrap();
    assert_eq!(said["relies_on"], json!([]));
    assert!(
        api.requests()
            .iter()
            .any(|r| r.path.ends_with("/cards/done"))
    );
}

#[test]
fn a_relied_on_card_that_has_not_shipped_is_named_with_its_lane_and_state() {
    let mut cards = four();
    cards[3].relies = vec!["held", "done"];
    cards.push(card("held", "lane-b", 2, "working"));
    cards.push(card("done", "lane-b", 3, "shipped"));
    let (api, _) = api(cards, None);
    let (out, _dir) = first(&api, &["--json", "--card", "c4", "--dry-run"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said: Value = serde_json::from_str(&text(&out).0).unwrap();
    assert_eq!(
        said["relies_on"],
        json!([{"card": "held", "lane": "lane-b", "state": "working"}])
    );
    let (out, _dir) = first(&api, &["--card", "c4", "--dry-run"]);
    assert!(
        text(&out)
            .0
            .contains("it relies on, not yet shipped: held (lane-b, working)\n"),
        "{:?}",
        text(&out)
    );
}

#[test]
fn a_card_claimed_between_two_swaps_is_no_longer_passed() {
    let (api, cards) = api(four(), Some("c2"));
    let (out, _dir) = first(&api, &["--json", "--card", "c4"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(order(&cards, "lane-a"), ["c4", "c1", "c3"]);
    let said: Value = serde_json::from_str(&text(&out).0).unwrap();
    assert_eq!(said["passed"], json!(["c1", "c3"]));
    assert_eq!(said["working"], json!(["c2", "w"]));
    let tried: Vec<Value> = edits(&api).iter().map(|e| e["card"].clone()).collect();
    assert_eq!(tried, [json!("c3"), json!("c2"), json!("c1")]);
}

#[test]
fn a_card_already_first_says_so_and_succeeds() {
    let (api, _) = api(four(), None);
    let (out, _dir) = first(&api, &["--card", "c1"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).0.starts_with("c1 is already first on lane-a\n"),
        "{:?}",
        text(&out)
    );
    assert!(edits(&api).is_empty());
}

#[test]
fn a_started_finished_or_cm_made_card_is_refused_saying_which() {
    let mut cards = four();
    let mut bug = card("bug-1", "lane-a", 1, "planned");
    bug.bug = true;
    cards.extend([bug, card("gone", "lane-a", 9, "shipped")]);
    let (api, _) = api(cards, None);
    for (named, said) in [
        ("w", "w has started (working)"),
        ("gone", "gone has finished (shipped)"),
        ("bug-1", "bug-1 is a bug card, made by cm"),
    ] {
        let (out, _dir) = first(&api, &["--card", named]);
        assert!(!out.status.success(), "{named}");
        assert!(text(&out).1.contains(said), "{named}: {:?}", text(&out));
    }
    assert!(edits(&api).is_empty());
}
