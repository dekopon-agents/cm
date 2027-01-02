use super::*;

const LANES: [&str; 3] = ["build", "check", "review"];

pub(super) fn three(rig: &Rig, room: u32) -> Api {
    rig.configure(&LANES.map(|name| (name, "codex-exec", "model-a", "high")));
    rig.basic(vec![
        lane("build", &["a", "b"], room, 0),
        lane("check", &["c", "d"], room, 0),
        lane("review", &["e", "f"], room, 0),
    ])
}

pub(super) fn hold_starts(api: &StandIn) -> [mpsc::Sender<()>; 3] {
    LANES.map(|name| api.hold(1, move |r| r.path.ends_with(&format!("/{name}/starts"))))
}

pub(super) fn first_round(api: &StandIn) {
    for name in LANES {
        calls(api, &format!("/{name}/starts"), 1);
    }
    assert_eq!(requests(api, "/starts").len(), 3);
    assert!(requests(api, "/claims").is_empty());
}

#[test]
fn three_lanes_record_starts_together_within_room_and_hourly_limits() {
    let rig = Rig::new();
    let mut state = three(&rig, 2);
    state.demand["lanes"][0]["capacity_left"] = json!(1);
    for generation in 1..=5 {
        wasted_start(
            &mut state.events,
            "check",
            rig.now - 120 + generation * 3,
            generation,
        );
    }
    let api = state.serve();
    let held = hold_starts(&api);
    let runner = rig.run(&api, "60");
    first_round(&api);
    drop(held);
    calls(&api, "/health", 1);
    calls(&api, "/asks", 4);
    runner.stop();
    assert_eq!(api.admissions().len(), 4);
    assert_eq!(requests(&api, "/starts").len(), 4);
    for (name, count) in LANES.into_iter().zip([1, 1, 2]) {
        assert_eq!(requests(&api, &format!("/{name}/starts")).len(), count);
    }
}

pub(super) fn check_launches(api: &StandIn, name: &str, cards: &[&str]) {
    let starts = requests(api, &format!("/{name}/starts"));
    let claims = requests(api, &format!("/{name}/claims"));
    assert_eq!(starts.len(), cards.len());
    assert_eq!(claims.len(), cards.len());
    let mut launches = BTreeSet::new();
    for (start, card) in starts.iter().zip(cards) {
        let launch = start.json()["launch"].clone();
        assert!(launches.insert(launch.to_string()));
        let claim = claims
            .iter()
            .find(|r| r.json()["launch"] == launch)
            .unwrap();
        assert_eq!(claim.json()["card"], *card);
    }
}

#[test]
fn only_claimable_cards_start_when_demand_includes_outside_waits() {
    let rig = Rig::new();
    let mut row = lane("build", &["ready", "plain"], 3, 0);
    row["outside"] = json!({
        "held": [{"after": "2000-01-01T00:00:00Z", "met": false}],
        "unreleased": [{"released": "lib", "version": "1.2.3", "met": false}],
        "offline": [{"live": "app", "met": false, "facts": [
            {"key": "app-1", "kind": "live", "row": "app", "repo": "o/r",
             "since": 10, "answer": "unknown", "reason": "unavailable"}
        ]}],
        "ready": [{"after": "2099-01-01T00:00:00Z", "met": true},
                  {"live": "app", "met": true}]
    });
    let wanted = row["outside"]["offline"][0]["facts"].clone();
    let state = rig.basic(vec![row]);
    let api = StandIn::start(move |req, _| {
        if req.path != FACTS {
            return state.answer(req);
        }
        let body = if req.method == "GET" {
            json!({"lineage":"l-1", "pass":1, "at":10, "wanted":wanted})
        } else {
            // A reply to a report cannot start work.
            json!({"lanes":[lane("build", &["offline"], 3, 0)]})
        };
        (200, body.to_string())
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 2);
    let facts = calls(&api, "/facts", 2);
    assert_eq!(facts[1].json()["readings"][0]["answer"], "unknown");
    runner.stop();
    check_launches(&api, "build", &["ready", "plain"]);
}

#[test]
fn a_five_second_admission_outage_keeps_both_rounds_in_one_pass() {
    let rig = Rig::new();
    rig.configure(&["build", "check"].map(|name| (name, "codex-exec", "model-a", "high")));
    let api = rig
        .basic(vec![
            lane("build", &["a", "b"], 2, 0),
            lane("check", &["c", "d"], 2, 0),
        ])
        .serve();
    let outage = std::cell::OnceCell::new();
    api.on_quota(move |req, n| {
        if req.method == "GET" {
            return (200, quota::accounts(&["codex"]));
        }
        // The first round has recorded both starts before the next two asks.
        if n >= 2 && outage.get_or_init(Instant::now).elapsed() < Duration::from_secs(5) {
            return (503, problem("store", "admission offline"));
        }
        (200, quota::answer(req).to_string())
    });
    let mut command = rig.cmd(&api);
    command.env("CM_PATIENCE_SECONDS", "15");
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, DEMAND).len(), 1);
    assert_eq!(requests(&api, "/starts").len(), 4, "{log}");
    assert!(api.admissions().len() > 4);
    assert!(
        log.contains("sending again") && !log.contains("Skipping starts"),
        "{log}"
    );
    calls(&api, "/asks", 4);
    check_launches(&api, "build", &["a", "b"]);
    check_launches(&api, "check", &["c", "d"]);
}

#[test]
fn a_503_on_each_start_read_still_starts_the_card_in_one_pass() {
    let rig = Rig::new();
    rig.two_engines();
    let state = rig.basic(vec![lane("build", &["plain"], 1, 0)]);
    const CARD: &str = "/v1/epochs/demo/cards/plain";
    let pending = RefCell::new(BTreeSet::from([DEMAND, EVENTS, BOARD, CARD]));
    let api = StandIn::start(move |req, _| {
        if req.path != EVENTS
            && pending
                .borrow_mut()
                .remove(req.path.split('?').next().unwrap())
        {
            return (503, problem("store", "read offline"));
        }
        if req.path == CARD {
            return engines::view("plain", None);
        }
        state.answer(req)
    });
    let first = Cell::new(true);
    api.on_quota(move |req, _| match req.method.as_str() {
        "GET" if first.replace(false) => (503, problem("store", "accounts offline")),
        "GET" => (200, quota::accounts(&["codex"])),
        _ => (200, quota::answer(req).to_string()),
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    for path in [DEMAND, EVENTS, BOARD, CARD, "/v1/quota/accounts"] {
        assert_eq!(
            requests(&api, path).len(),
            if path == EVENTS { 3 } else { 2 },
            "{path}: {log}"
        );
    }
    assert!(!log.contains("Skipping starts"), "{log}");
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    calls(&api, "/asks", 1);
    check_launches(&api, "build", &["plain"]);
}

#[test]
fn a_persistent_admission_outage_stops_the_provider_once_for_the_pass() {
    let rig = Rig::new();
    let api = rig
        .basic(vec![lane("build", &["a", "b", "c"], 3, 0)])
        .serve();
    api.on_quota(|req, _| {
        if req.method == "GET" {
            (200, quota::accounts(&["codex"]))
        } else {
            (503, problem("store", "admission offline"))
        }
    });
    let runner = rig.run(&api, "60");
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    assert_eq!(api.admissions().len(), 2, "{log}");
    assert_eq!(log.matches("Skipping starts").count(), 1, "{log}");
    assert!(log.contains("admission offline. Skipping starts"), "{log}");
    assert!(requests(&api, "/starts").is_empty());
    assert_eq!(log.matches("pass ended").count(), 1, "{log}");
}

#[test]
fn one_lane_waits_for_each_answer_in_queue_order() {
    let rig = Rig::new();
    let api = rig
        .basic(vec![lane("build", &["a", "b", "c"], 3, 0)])
        .serve();
    let first = api.hold(1, |r| r.path.ends_with("/starts"));
    let runner = rig.run(&api, "60");
    calls(&api, "/starts", 1);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert_eq!(api.admissions().len(), 1);
    drop(first);
    calls(&api, "/asks", 3);
    runner.stop();
    check_launches(&api, "build", &["a", "b", "c"]);
}

#[test]
fn one_probe_per_round_and_one_admission_per_launch() {
    let rig = Rig::new();
    let api = three(&rig, 2).serve();
    tool(
        &rig.path("bin"),
        "codex",
        "echo status >> \"$HOME/status-calls\"; exit 2",
    );
    let held = api.hold(1, |r| r.path.ends_with("/quota/admit"));
    let runner = rig.run(&api, "60");
    calls(&api, "/quota/admit", 3);
    drop(held);
    calls(&api, "/health", 1);
    calls(&api, "/asks", 6);
    runner.stop();
    assert_eq!(api.admissions().len(), 6);
    assert_eq!(
        fs::read_to_string(rig.path("home/status-calls"))
            .unwrap()
            .lines()
            .count(),
        2
    );
    check_launches(&api, "build", &["a", "b"]);
    check_launches(&api, "check", &["c", "d"]);
    check_launches(&api, "review", &["e", "f"]);
}

#[test]
fn an_interrupt_finishes_all_sent_starts_and_nothing_more() {
    let rig = Rig::new();
    let api = three(&rig, 2).serve();
    let held = hold_starts(&api);
    let runner = rig.run(&api, "60");
    first_round(&api);
    runner.interrupt();
    drop(held);
    runner.finish();
    calls(&api, "/asks", 3);
    assert_eq!(api.admissions().len(), 3);
    for (name, card) in LANES.into_iter().zip(["a", "c", "e"]) {
        check_launches(&api, name, &[card]);
    }
}

#[test]
fn a_refusal_and_a_lost_reply_leave_the_other_lane_free_to_launch() {
    let rig = Rig::new();
    let state = three(&rig, 1);
    let first = Cell::new(true);
    let api = StandIn::start_with(move |req, _| {
        if req.path.ends_with("/build/starts") {
            return (409, problem("nothing_claimable", "taken")).into();
        }
        let answer = state.answer(req);
        if req.path.ends_with("/check/starts") && first.replace(false) {
            return Reply::Disconnect;
        }
        answer.into()
    });
    let retry = api.hold(1, |r| r.path.ends_with("/check/starts"));
    let runner = rig.run(&api, "60");
    calls(&api, "/check/starts", 2);
    calls(&api, "/review/claims", 1);
    drop(retry);
    calls(&api, "/asks", 2);
    let log = text(&runner.stop()).1;
    assert!(log.contains("taken"), "{log}");
    assert_eq!(api.admissions().len(), 3);
    assert!(requests(&api, "/build/claims").is_empty());
    let starts = requests(&api, "/check/starts");
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0].json(), starts[1].json());
    let claims = requests(&api, "/check/claims");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].json()["launch"], starts[0].json()["launch"]);
    check_launches(&api, "review", &["e"]);
}

#[test]
fn a_hold_stops_later_asks_but_each_pending_ask_gets_its_answer() {
    let rig = Rig::new();
    let mut state = three(&rig, 2);
    state.events[0]["at"] = json!(rig.now - 2 * 86_400);
    let api = state.serve();
    api.on_quota(|req, n| quota::after_grant(req, usize::from(n == 0), true));
    let held = api.hold(1, |r| r.path.ends_with("/quota/admit"));
    let runner = rig.run(&api, "60");
    calls(&api, "/quota/admit", 3);
    drop(held);
    calls(&api, "/health", 1);
    calls(&api, "/asks", 2);
    let log = text(&runner.stop()).1;
    for lane in LANES {
        assert!(
            log.contains(&format!("{lane} held (codex paid permission withdrawn)")),
            "{log}"
        );
    }
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
    assert_eq!(api.admissions().len(), 3);
    assert_eq!(requests(&api, "/starts").len(), 2);
}
