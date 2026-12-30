//! The standing loop's daily sweep of finished cards.

use super::*;

fn frequent(rig: &Rig, api: &StandIn) -> Runner {
    let mut command = rig.cmd(api);
    command.env("CM_TEST_EVERY_MS", "100");
    rig.run_with(command, "1")
}

#[test]
fn one_run_token_and_cutoff_cover_all_1001_cards() {
    let rig = Rig::new();
    let plan = rig.path("tokens/demo/@plan.jwt");
    assert!(!plan.exists());
    let state = rig.basic(vec![]);
    let batch = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path != ARCHIVE {
            return state.answer(req);
        }
        let first = batch.get() * 500;
        batch.set(batch.get() + 1);
        let end = (first + 500).min(1001);
        let cards: Vec<_> = (first..end).map(|i| format!("old-{i}")).collect();
        (200, json!({"cards":cards, "left":1001-end}).to_string())
    });
    let hold = api.hold(1, |req| req.path == ARCHIVE);
    let now = || UNIX_EPOCH.elapsed().unwrap().as_secs();
    let before = now();
    let runner = frequent(&rig, &api);
    let cutoff = calls(&api, ARCHIVE, 1)[0].json()["ended_before"]
        .as_u64()
        .unwrap();
    let received = now();
    let week = 7 * 86400;
    assert!((before..=received).contains(&(cutoff + week + 120)));
    let api_clock = received - 60;
    assert!(cutoff <= api_clock - week);
    // Recomputing the cutoff for the second batch would change it.
    thread::sleep(Duration::from_secs(1));
    hold.send(()).unwrap();
    drain::more_passes(&api, 2);
    let log = text(&runner.stop()).1;
    let token = fs::read_to_string(rig.path("tokens/demo/@run.jwt")).unwrap();
    let sent = requests(&api, ARCHIVE);
    assert_eq!(sent.len(), 3, "{log}");
    for req in sent {
        assert_eq!(req.method, "POST");
        assert!(req.header("authorization") == Some(&format!("Bearer {}", token.trim())));
        assert_eq!(
            req.json(),
            json!({
                "ended_before": cutoff, "reason": "finished more than a week ago"
            })
        );
    }
    assert!(!plan.exists());
    assert_eq!(log.matches("archived").count(), 1, "{log}");
    assert!(log.contains("1001 confirmed archived"), "{log}");
}

#[test]
fn only_a_standing_loop_archives_and_an_empty_sweep_is_silent() {
    let rig = Rig::new();
    let state = rig.basic(vec![]);
    let api = named::serve(move |req| match req.path.as_str() {
        "/health" => named::health("0.2.11"),
        _ => state.answer(req),
    });
    let once = rig.cmd(&api).args(["run", "--once"]).output().unwrap();
    assert!(once.status.success(), "{:?}", text(&once));
    rig.run_with_args(rig.cmd(&api), "60", &["--card", "A"])
        .finish();
    assert!(requests(&api, ARCHIVE).is_empty());

    for start in 1..=2 {
        let runner = rig.run(&api, "60");
        calls(&api, LOOP, start);
        let log = text(&runner.stop()).1;
        assert_eq!(requests(&api, ARCHIVE).len(), start, "{log}");
        assert!(!log.contains("archive"), "{log}");
    }
}

#[test]
fn a_drain_archives_after_a_failed_copy_and_stops_on_no_progress() {
    let rig = Rig::new();
    let mut state = rig.basic(vec![]);
    state.copy_age = None;
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/v1/copies" => (503, problem("store", "copy failed")),
        ARCHIVE if first.replace(false) => {
            (200, json!({"cards":["a","b","c"],"left":1}).to_string())
        }
        ARCHIVE => (200, json!({"cards":[],"left":1}).to_string()),
        _ => state.answer(req),
    });
    let hold = api.hold(1, |req| req.path == DEMAND);
    let runner = rig.run(&api, "60");
    calls(&api, DEMAND, 1);
    runner.signal("TERM");
    hold.send(()).unwrap();
    let log = text(&runner.finish()).1;
    assert!(log.contains("cm run: drained"), "{log}");
    assert!(log.contains("store: copy failed"), "{log}");
    assert_eq!(requests(&api, ARCHIVE).len(), 2, "{log}");
    assert!(log.contains("3 confirmed archived"), "{log}");
}

#[test]
fn refusal_or_no_answer_ends_the_sweep_without_holding_starts() {
    for failed in [1, 2] {
        for disconnect in [false, true] {
            let rig = Rig::new();
            let state = rig.basic(vec![lane("build", &["next"], 1, 0)]);
            let batch = Cell::new(0);
            let api = StandIn::start_with(move |req, _| match req.path.as_str() {
                DEMAND if batch.get() == 0 => (200, json!({"lanes":[]}).to_string()).into(),
                ARCHIVE => {
                    batch.set(batch.get() + 1);
                    if batch.get() < failed {
                        (200, json!({"cards":["old"],"left":1}).to_string()).into()
                    } else if disconnect {
                        Reply::Disconnect
                    } else {
                        (409, problem("archive_live", "still live")).into()
                    }
                }
                _ => state.answer(req).into(),
            });
            let runner = frequent(&rig, &api);
            calls(&api, "/asks", 1);
            drain::more_passes(&api, 1);
            let log = text(&runner.stop()).1;
            assert_eq!(requests(&api, ARCHIVE).len(), failed, "{log}");
            assert!(requests(&api, "/faults").is_empty());
            assert!(requests(&api, "/stalls").is_empty());
            let cause = if disconnect {
                "the API did not answer"
            } else {
                "refused archive_live: still live"
            };
            assert_eq!(
                log.matches(&format!("cm run: archive: {cause}")).count(),
                1,
                "{log}"
            );
            assert_eq!(log.contains("1 confirmed archived"), failed == 2, "{log}");
        }
    }
}

#[test]
fn an_interrupt_during_the_copy_skips_the_sweep() {
    let rig = Rig::new();
    let mut state = rig.basic(vec![]);
    state.copy_age = None;
    let api = state.serve();
    let hold = api.hold(1, |req| req.path == "/v1/copies");
    let runner = rig.run(&api, "60");
    calls(&api, "/v1/copies", 1);
    runner.interrupt();
    hold.send(()).unwrap();
    runner.finish();
    assert!(requests(&api, ARCHIVE).is_empty());
}

#[test]
fn an_interrupt_leaves_the_next_batch_for_a_restart() {
    let rig = Rig::new();
    let state = rig.basic(vec![]);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        ARCHIVE if first.replace(false) => (200, json!({"cards":["a"],"left":2}).to_string()),
        ARCHIVE => (200, json!({"cards":["b","c"],"left":0}).to_string()),
        _ => state.answer(req),
    });
    let hold = api.hold(1, |req| req.path == ARCHIVE);
    let runner = rig.run(&api, "60");
    calls(&api, ARCHIVE, 1);
    runner.interrupt();
    hold.send(()).unwrap();
    let log = text(&runner.finish()).1;
    assert_eq!(requests(&api, ARCHIVE).len(), 1, "{log}");
    assert!(log.contains("1 confirmed archived"), "{log}");
    let runner = rig.run(&api, "60");
    calls(&api, ARCHIVE, 2);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, ARCHIVE).len(), 2, "{log}");
    assert!(log.contains("2 confirmed archived"), "{log}");
}

#[test]
fn archive_and_unarchive_leave_both_stall_clocks_alone() {
    for verb in ["archive", "unarchive"] {
        let rig = Rig::new();
        let mut state = rig.basic(vec![lane("build", &["older"], 0, 0)]);
        let old = rig.now - 2 * 86400;
        state.events[0]["at"] = json!(old);
        prior_start(&mut state.events, "build", old + 1, "older", 3);
        state
            .events
            .push(json!({"seq":4,"at":rig.now,"actor":"test","verb":verb,
            "event":{"verb":verb,"reason":"records","cards":["other"]}}));
        let mut view = expired_view(&state.events[1]["launch"], old + 60);
        view["history"] = json!([{"seq":5,"at":rig.now,"actor":"test","verb":verb,
            "event":{"verb":verb,"reason":"records","card":"older","count":1}}]);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/cards/older") {
                return (200, view.to_string());
            }
            state.answer(req)
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let log = text(&runner.stop()).1;
        let stalls = requests(&api, "/stalls");
        assert_eq!(stalls.len(), 1, "{verb}: {log}");
        assert_eq!(stalls[0].json()["card"], "older");
    }
}

#[test]
fn one_eligible_card_then_an_empty_repeat_use_only_the_loop_grant() {
    let rig = Rig::new();
    let state = rig.basic(vec![]);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        ARCHIVE if first.replace(false) => (200, json!({"cards":["old"],"left":0}).to_string()),
        _ => state.answer(req),
    });
    for n in 1..=2 {
        let runner = rig.run(&api, "60");
        calls(&api, LOOP, n);
        let log = text(&runner.stop()).1;
        assert_eq!(log.contains("1 confirmed archived"), n == 1, "{log}");
        quota::assert_scope(&requests(&api, ARCHIVE)[n - 1], "run");
    }
    assert!(!rig.path("tokens/demo/@plan.jwt").exists());
}
