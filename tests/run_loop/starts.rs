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

fn check_launches(api: &StandIn, name: &str, cards: &[&str]) {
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
    let api = three(&rig, 2).serve();
    api.on_quota(|req, n| quota::after_grant(req, usize::from(n == 0), true));
    let held = api.hold(1, |r| r.path.ends_with("/quota/admit"));
    let runner = rig.run(&api, "60");
    calls(&api, "/quota/admit", 3);
    drop(held);
    calls(&api, "/health", 1);
    calls(&api, "/asks", 2);
    let log = text(&runner.stop()).1;
    assert!(log.contains("paid permission withdrawn"), "{log}");
    assert_eq!(api.admissions().len(), 3);
    assert_eq!(requests(&api, "/starts").len(), 2);
}
