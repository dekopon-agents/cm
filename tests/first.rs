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
    id: String,
    lane: &'static str,
    position: u64,
    state: &'static str,
    after_board: Option<&'static str>,
    archived: bool,
    bug: bool,
    relies: Vec<&'static str>,
    waits_on: Vec<Value>,
    after_swap: Option<Vec<Value>>,
    outside: Vec<Value>,
    outside_after_swap: Option<Vec<Value>>,
    edits: u32,
}

fn card(id: &str, lane: &'static str, position: u64, state: &'static str) -> Card {
    Card {
        id: id.to_owned(),
        lane,
        position,
        state,
        after_board: None,
        archived: false,
        bug: false,
        relies: Vec::new(),
        waits_on: Vec::new(),
        after_swap: None,
        outside: Vec::new(),
        outside_after_swap: None,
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
        "line": {"card": c.id, "lane": c.lane, "stale": [], "state": c.state, "waits_on": c.waits_on},
        "lineage": "l-1"});
    if !c.outside.is_empty() {
        seen["line"]["outside"] = json!(c.outside);
    }
    if c.archived {
        seen["line"]["archived"] = json!({"at": 42, "actor": "planner", "reason": "done"});
    }
    seen
}

/// Serves `cards`. After the first swap it applies, the card `claim` names is claimed.
fn api(cards: Vec<Card>, claim: Option<&'static str>) -> (StandIn, Arc<Mutex<Vec<Card>>>) {
    serve(cards, claim, |_, _| {})
}

fn serve(
    cards: Vec<Card>,
    claim: Option<&'static str>,
    change_queue: impl Fn(&mut Vec<Value>, usize) + Send + 'static,
) -> (StandIn, Arc<Mutex<Vec<Card>>>) {
    let kept = Arc::new(Mutex::new(cards));
    let cards = kept.clone();
    let api = StandIn::start(move |req, n| {
        let mut cards = cards.lock().unwrap();
        let path = req.path.strip_prefix("/v1/epochs/demo/").unwrap();
        if path.starts_with("board") {
            let line = json!({"input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0, "unknown": 0});
            // Shipped cards leave the board; the rest come by name, not by seat.
            let mut live: Vec<&Card> = cards.iter().filter(|c| c.state != "shipped").collect();
            live.sort_by_key(|c| &c.id);
            let lines: Vec<Value> = live.iter().map(|c| view(c)["line"].clone()).collect();
            for card in cards.iter_mut() {
                if let Some(state) = card.after_board.take() {
                    card.state = state;
                }
            }
            return (200, json!({"cards": lines, "lanes": [], "forces": 0, "preflight_rejections": 0,
                "costs": {"work": line, "gate": line, "preflight": line, "triage": line, "waste": line}})
                .to_string());
        }
        if path == "lanes/lane-a/queue" {
            let live = cards
                .iter()
                .filter(|c| c.lane.eq_ignore_ascii_case("lane-a") && c.state != "shipped");
            // A working card with a lapsed lease can be claimed again.
            let mut rows: Vec<_> = live
                .rev()
                .zip(1..)
                .map(|(c, position)| {
                    let mut row = json!({"card": c.id.to_ascii_uppercase(), "position": position,
                        "claimable": c.relies.is_empty() && c.waits_on.is_empty(), "seat": view(c)["detail"]["seat"]});
                    if c.state == "submitted" {
                        row["claimable"] = json!(false);
                        row["hold"] = json!({"kind": "submitted"});
                    }
                    row
                })
                .collect();
            change_queue(&mut rows, n);
            return (200, json!({"lane":"lane-a", "cards":rows}).to_string());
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
        if let Some(waits) = cards[i].after_swap.take() {
            cards[i].waits_on = waits;
        }
        if let Some(outside) = cards[i].outside_after_swap.take() {
            cards[i].outside = outside;
        }
        if let Some(c) = cards.iter_mut().find(|c| Some(c.id.as_str()) == claim) {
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
fn order(cards: &Mutex<Vec<Card>>, lane: &str) -> Vec<String> {
    let mut on: Vec<Card> = cards
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.lane == lane && c.state == "planned")
        .cloned()
        .collect();
    on.sort_by_key(|c| c.position);
    on.into_iter().map(|c| c.id).collect()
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
fn a_dry_run_reads_the_queue_once_regardless_of_how_many_cards_follow() {
    for later in [10, 100] {
        let mut cards = four();
        cards.extend((0..later).map(|i| card(&format!("later-{i}"), "lane-a", 8 + i, "planned")));
        let (api, _) = api(cards, None);
        let (out, _dir) = first(&api, &["--card", "c4", "--dry-run"]);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            text(&out).0,
            "c4 would go first on lane-a, passing c1 c2 c3\n\
             being worked on lane-a now: w\n\
             it relies on no card that has not shipped\n"
        );
        let reads = api.requests();
        assert!(reads.iter().all(|r| r.method == "GET"));
        assert!(reads[0].path.ends_with("/cards/c4"));
        assert!(board_read(&reads[1]));
        assert_eq!(reads.len(), 3, "{later} later cards");
        assert!(reads[2].path.ends_with("/lanes/lane-a/queue"));
    }
}

#[test]
fn without_planned_peers_the_board_suffices() {
    let mut cards = four();
    cards.retain(|c| c.id == "c4" || c.lane == "lane-b" || c.state == "working");
    let (api, _) = api(cards, None);
    let (out, _dir) = first(&api, &["--card", "c4", "--dry-run"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "c4 is already first on lane-a\n\
        being worked on lane-a now: w\n\
        it relies on no card that has not shipped\n"
    );
    let reads = api.requests();
    assert_eq!(reads.len(), 2);
    assert!(reads[0].path.ends_with("/cards/c4"));
    assert!(board_read(&reads[1]));
}

#[test]
fn a_bug_wait_survives_the_preview_and_the_move() {
    let bug = json!({"card":"patch~bug~1","lane":"triage"});
    for json in [false, true] {
        let mut cards = four();
        cards[3].id = "patch".into();
        cards[3].waits_on.push(bug.clone());
        let (api, cards) = api(cards, None);
        for preview in [true, false] {
            let mut args = vec!["--card", "patch"];
            if preview {
                args.push("--dry-run");
            }
            if json {
                args.push("--json");
            }
            let (out, _dir) = first(&api, &args);
            assert!(out.status.success(), "{:?}", text(&out));
            if preview {
                assert!(api.writes().is_empty());
                assert_eq!(api.requests().len(), 3);
            } else {
                assert_eq!(order(&cards, "lane-a"), ["patch", "c1", "c2", "c3"]);
                assert_eq!(api.requests().len(), 3 + 12);
            }
            if json {
                let said: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(said["passed"], json!(["c1", "c2", "c3"]));
                assert_eq!(said["working"], json!(["w"]));
                assert_eq!(said["relies_on"], json!([]));
                assert_eq!(said["waits_on"], json!([bug]));
                assert!(said.get("outside").is_none());
            } else {
                let said = text(&out).0;
                let action = if preview {
                    "would go first on lane-a, passing"
                } else {
                    "is now first on lane-a, having passed"
                };
                assert!(
                    said.starts_with(&format!("patch {action} c1 c2 c3\n")),
                    "{said}"
                );
                assert!(
                    said.contains("it still waits for patch~bug~1 on triage"),
                    "{said}"
                );
            }
        }
    }
}

#[test]
fn a_preflight_wait_is_visible_with_only_two_reads_when_already_first() {
    let mut patch = card("patch", "lane-a", 1, "planned");
    patch
        .waits_on
        .push(json!({"card":"patch~pre~1","lane":"check"}));
    let (api, _) = api(vec![patch], None);
    let (out, _dir) = first(&api, &["--card", "patch"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said = text(&out).0;
    assert!(
        said.starts_with("patch is already first on lane-a\n"),
        "{said}"
    );
    assert!(
        said.contains("it still waits for patch~pre~1 on check"),
        "{said}"
    );
    assert_eq!(api.requests().len(), 2);
    let (out, _dir) = first(&api, &["--card", "patch", "--dry-run", "--json"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(said["passed"], json!([]));
    assert_eq!(
        said["waits_on"],
        json!([{"card":"patch~pre~1","lane":"check"}])
    );
    assert_eq!(api.requests().len(), 4);
    assert!(api.writes().is_empty());
}

#[test]
fn the_final_waits_include_only_unmet_dates_and_name_each_dependency_once() {
    let waits = vec![
        json!({"card":"SEED","lane":"lane-b"}),
        json!({"card":"patch~bug~1","lane":"triage"}),
    ];
    let unmet = json!({"after":"1999-02-01T10:00:00Z","met":false});
    for json in [true, false] {
        let mut patch = card("patch", "lane-a", 2, "planned");
        patch.relies.push("seed");
        patch
            .waits_on
            .push(json!({"card":"patch~pre~1","lane":"check"}));
        patch.after_swap = Some(waits.clone());
        patch.outside = vec![
            json!({"after":"1999-01-01T00:00:00Z","met":true}),
            unmet.clone(),
        ];
        let (api, _) = api(
            vec![
                card("peer", "lane-a", 1, "planned"),
                patch,
                card("seed", "lane-b", 1, "working"),
            ],
            None,
        );
        let mut args = vec!["--card", "patch"];
        if json {
            args.push("--json");
        }
        let (out, _dir) = first(&api, &args);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(api.requests().len(), 9);
        if json {
            let said: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(
                said["relies_on"],
                json!([{"card":"seed","lane":"lane-b","state":"working"}])
            );
            assert_eq!(said["waits_on"], json!(waits));
            assert_eq!(said["outside"], json!([unmet]));
        } else {
            assert_eq!(
                text(&out).0,
                "patch is now first on lane-a, having passed peer\n\
                nothing is being worked on lane-a now\n\
                it relies on, not yet shipped: seed (lane-b, working)\n\
                it still waits for patch~bug~1 on triage\n\
                it still waits until 1999-02-01T10:00:00Z\n"
            );
        }
    }
}

fn park_and_live_waits() -> Vec<Value> {
    vec![
        json!({"parked":"planner","note":"waiting on a decision","met":false}),
        json!({"live":"app","version":"1.3.0","met":false,"facts":[
            {"key":"app-1","kind":"live","row":"app","repo":"o/app","since":10,
             "answer":"no","last":{"answer":"no","seen":"1.2.0","start":20,"pass":3,"since":10}}
        ]}),
    ]
}

#[test]
fn release_and_live_waits_show_the_api_readings_without_date_wording() {
    let mut patch = card("patch", "lane-a", 1, "planned");
    let mut waits = park_and_live_waits();
    waits.extend([
        json!({"released":"lib","version":"1.2.3","met":false,"facts":[
            {"key":"lib-1","kind":"released","row":"lib","repo":"o/lib","since":10,
             "answer":"no","last":{"answer":"no","seen":"1.2.2","start":20,"pass":3,"since":10}}
        ]}),
        json!({"live":"web","met":false,"facts":[
            {"key":"web-1","kind":"live","row":"web","repo":"o/web","since":10,
             "answer":"unknown","reason":"unavailable"}
        ]}),
    ]);
    patch.outside = waits.clone();
    patch.outside.push(json!({"live":"done","met":true}));
    let (api, _) = api(vec![patch], None);
    let (out, _dir) = first(&api, &["--card", "patch", "--dry-run"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(api.requests().len(), 2);
    assert!(api.writes().is_empty());
    assert_eq!(
        text(&out).0,
        "patch is already first on lane-a\n\
         nothing is being worked on lane-a now\n\
         it relies on no card that has not shipped\n\
         it is parked by planner: waiting on a decision\n\
         it still waits for app 1.3.0 to go live\n  o/app: no, last saw 1.2.0\n\
         it still waits for lib 1.2.3 to be released\n  o/lib: no, last saw 1.2.2\n\
         it still waits for web to go live\n  o/web: unknown (unavailable)\n"
    );
    let (out, _dir) = first(&api, &["--card", "patch", "--dry-run", "--json"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        said,
        json!({"card":"patch","lane":"lane-a","dry_run":true,"passed":[],
            "working":[],"relies_on":[],"outside":waits})
    );
    assert_eq!(api.requests().len(), 4);
    assert!(api.writes().is_empty());
}

#[test]
fn a_preview_and_move_show_only_the_parks_and_live_waits_still_in_effect() {
    let remaining = park_and_live_waits();
    let mut before = remaining.clone();
    before.push(json!({"live":"web","met":false}));
    for json in [true, false] {
        let mut patch = card("patch", "lane-a", 2, "planned");
        patch.outside = before.clone();
        patch.outside_after_swap = Some(remaining.clone());
        let (api, cards) = api(vec![card("peer", "lane-a", 1, "planned"), patch], None);
        for preview in [true, false] {
            let mut args = vec!["--card", "patch"];
            if json {
                args.push("--json");
            }
            if preview {
                args.push("--dry-run");
            }
            let (out, _dir) = first(&api, &args);
            assert!(out.status.success(), "{:?}", text(&out));
            if preview {
                assert_eq!(api.requests().len(), 3);
                assert!(api.writes().is_empty());
            } else {
                assert_eq!(api.requests().len(), 3 + 8);
                assert_eq!(api.writes().len(), 1);
                assert_eq!(order(&cards, "lane-a"), ["patch", "peer"]);
            }
            if json {
                let said: Value = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(said["passed"], json!(["peer"]));
                let waits = if preview { &before } else { &remaining };
                assert_eq!(said["outside"], json!(waits));
            } else {
                let (action, extra) = if preview {
                    (
                        "would go first on lane-a, passing",
                        "it still waits for web to go live\n",
                    )
                } else {
                    ("is now first on lane-a, having passed", "")
                };
                assert_eq!(
                    text(&out).0,
                    format!(
                        "patch {action} peer\n\
                     nothing is being worked on lane-a now\n\
                     it relies on no card that has not shipped\n\
                     it is parked by planner: waiting on a decision\n\
                     it still waits for app 1.3.0 to go live\n  o/app: no, last saw 1.2.0\n{extra}"
                    )
                );
            }
        }
    }
}

#[test]
fn blocked_work_keeps_its_seat_and_lapsed_work_keeps_its_board_order() {
    let mut cards = four();
    cards[1].relies.push("elsewhere");
    cards[1].lane = "LANE-A";
    let mut bug = card("bug-1", "lane-a", 1, "planned");
    bug.bug = true;
    cards.extend([bug, card("z", "lane-a", 6, "working")]);
    let (api, _) = api(cards, None);
    let (out, _dir) = first(&api, &["--json", "--card", "c4", "--dry-run"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(said["passed"], json!(["c1", "c2", "c3"]));
    assert_eq!(said["working"], json!(["w", "z"]));
    assert_eq!(api.requests().len(), 3);
}

#[test]
fn a_submitted_peer_returned_for_fixes_keeps_its_place_before_swaps() {
    for dry_run in [false, true] {
        let mut cards = four();
        cards[1].state = "submitted";
        cards[1].after_board = Some("planned");
        let (api, cards) = api(cards, None);
        let mut args = vec!["--json", "--card", "c4"];
        if dry_run {
            args.push("--dry-run");
        }
        let (out, _dir) = first(&api, &args);
        assert!(out.status.success(), "{:?}", text(&out));
        if dry_run {
            assert!(api.writes().is_empty());
        } else {
            assert_eq!(order(&cards, "lane-a"), ["c4", "c1", "c2", "c3"]);
        }
        let said: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(said["passed"], json!(["c1", "c2", "c3"]));
    }
}

#[test]
fn a_peer_that_submits_between_reads_leaves_the_working_list() {
    let mut cards = four();
    cards[4].after_board = Some("submitted");
    let (api, _) = api(cards, None);
    let (out, _dir) = first(&api, &["--json", "--card", "c4", "--dry-run"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(said["working"], json!([]));
    assert_eq!(said["passed"], json!(["c1", "c2", "c3"]));
    assert_eq!(api.requests().len(), 6);
}

#[test]
fn an_inconsistent_queue_stops_after_one_refresh_before_any_swap() {
    for (change, card) in [
        ("missing", "c2"),
        ("claimed", "c2"),
        ("moved", "c4"),
        ("new", "extra"),
    ] {
        let (api, _) = serve(four(), None, move |rows, n| {
            assert!(n < 6, "repeated queue refresh");
            let index = rows
                .iter()
                .position(|row| row["card"] == card.to_ascii_uppercase());
            match change {
                "missing" => {
                    rows.remove(index.unwrap());
                }
                "claimed" => {
                    let row = &mut rows[index.unwrap()];
                    row["claimable"] = json!(false);
                    row["hold"] = json!({"kind":"leased"});
                }
                "moved" => rows[index.unwrap()]["seat"]["position"] = json!(1),
                _ => rows.push(json!({"card":card, "claimable":true, "position":6,
                     "seat":{"band":"work","position":8}})),
            }
        });
        let (out, _dir) = first(&api, &["--card", "c4"]);
        assert!(!out.status.success(), "{change}: {:?}", text(&out));
        assert_eq!(
            text(&out).1,
            format!(
                "cm: reads of lane-a still disagree about {card}. Check cm queue --lane lane-a and try again\n"
            )
        );
        assert!(api.writes().is_empty());
        assert_eq!(api.requests().len(), 6);
    }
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
