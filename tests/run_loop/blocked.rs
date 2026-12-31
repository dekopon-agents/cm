//! Replay local starts and detached workers against the actual watch, including restarts.
use super::*;

const FIRST: u64 = 1_767_225_600;
const CHECK: &str = "blue~check~1";
const SHIP: &str = "red~ship~1";

pub(super) fn at(rig: &Rig, api: &StandIn, now: u64) -> Command {
    let mut cmd = rig.cmd(api);
    let clock = rig.path("clock");
    fs::write(&clock, now.to_string()).unwrap();
    cmd.env("CM_TEST_BLOCKED_CLOCK", clock);
    cmd
}

// An independent yield on poll two lets a quiet watch exit normally.
fn watch(rig: &Rig, now: u64, json: bool) -> String {
    poll(rig, now, json, &[])
}

fn poll(rig: &Rig, now: u64, json: bool, extra: &[&str]) -> String {
    let api = StandIn::start(|req, n| {
        if req.path.ends_with("/yields") {
            let yields = if n < 2 {
                json!([])
            } else {
                json!([{"card":"later","lane":"disputes","kind":"round_cap",
                    "subject":"other","opened":1,"age":2000}])
            };
            return (200, json!({"yields":yields}).to_string());
        }
        no_history(req).unwrap()
    });
    let mut cmd = at(rig, &api, now);
    if json {
        cmd.arg("--json");
    }
    let child = cmd
        .env("CM_WATCH_POLL_MS", "10")
        .args(["watch", "--loop", "settings.toml"])
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let line = text(&Runner(Some(child)).finish()).0;
    assert_eq!(line.lines().count(), 1);
    assert!(api.writes().is_empty());
    assert_eq!(
        api.requests().len(),
        if line.contains("later") { 4 } else { 2 }
    );
    line
}

fn quiet(rig: &Rig, now: u64) {
    let line = watch(rig, now, false);
    assert!(line.contains("kind=yield"), "{line}");
}

pub(super) fn wake(rig: &Rig, since: u64, card: &str, lane: &str, step: &str) -> Value {
    let wake: Value = serde_json::from_str(&watch(rig, since + 900, true)).unwrap();
    assert_eq!(wake["kind"], "blocked", "{wake}");
    assert_eq!(wake["card"], card);
    assert_eq!(wake["lane"], lane);
    assert_eq!(wake["step"], step);
    assert_eq!(
        wake["since"],
        stamp(time::OffsetDateTime::from_unix_timestamp(since as i64).unwrap())
    );
    wake
}

#[test]
fn only_selected_starts_keep_their_first_opportunity() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    let broken = rig.path("logs/build");
    create(&rig.path("logs"));
    fs::write(&broken, "not a directory").unwrap();
    let pass = |now, row, quota, paused| {
        let state = rig.basic(vec![row]);
        let api = StandIn::start(move |req, _| {
            if req.path == BOARD && paused {
                return (
                    200,
                    board(json!([{"lane":"build","paused":true}])).to_string(),
                );
            }
            if req.path.ends_with("/starts") {
                return (409, problem("nothing_claimable", &format!("refusal {now}")));
            }
            state.answer(req)
        });
        if quota {
            api.on_quota(|req, _| quota::after_grant(req, 1, true));
        }
        let runner = rig.run_with(at(&rig, &api, now), "60");
        calls(&api, "/health", 1);
        runner.stop();
        assert!(requests(&api, "/claims").is_empty());
        requests(&api, "/starts").len()
    };
    let ready = || lane("build", &["freed"], 1, 0);
    for (i, (row, quota, paused)) in [
        (lane("build", &[], 1, 0), false, false),
        (lane("build", &["first", "freed"], 1, 0), false, false),
        (lane("build", &["freed"], 0, 0), false, false),
        (lane("build", &["freed"], 1, 1), false, false),
        (ready(), true, false),
        (ready(), false, true),
    ]
    .into_iter()
    .enumerate()
    {
        let now = FIRST + i as u64 * 2000;
        assert_eq!(pass(now, row, quota, paused), 0);
        let starts = &rig.status()["blocked_starts"];
        if i == 1 {
            assert_eq!(starts.as_array().unwrap().len(), 1);
            assert_eq!(starts[0]["card"], "first");
        } else {
            assert!(starts.is_null(), "{starts}");
            quiet(&rig, now + 900);
        }
        assert_eq!(pass(now + 1000, ready(), false, false), 0);
        quiet(&rig, now + 1899);
    }
    let since = FIRST + 11000;
    fs::rename(&broken, rig.path("obstacle")).unwrap();
    assert_eq!(pass(since + 899, ready(), false, false), 1);
    quiet(&rig, since + 899);
    assert_eq!(pass(since + 900, ready(), false, false), 1);
    let start = wake(&rig, since, "freed", "build", "start");
    assert!(start.get("launch").is_none());
    assert!(!start.to_string().contains("refusal"));
    quiet(&rig, since + 1000);
    let api = rig.basic(vec![ready()]).serve();
    let runner = rig.run_with(at(&rig, &api, since + 1100), "60");
    calls(&api, "/asks", 1);
    runner.stop();
    quiet(&rig, since + 2100);
    let gate = || lane("ship", &[SHIP], 1, 0);
    for offset in [0, 899, 900] {
        let now = since + 2200 + offset;
        if offset == 899 {
            let state = rig.basic(vec![gate(), lane("build", &["other"], 1, 0)]);
            let api = StandIn::start(move |req, _| {
                if req.path.ends_with("/ship/starts") {
                    return (409, problem("nothing_claimable", "try again"));
                }
                state.answer(req)
            });
            let runner = rig.run_with(at(&rig, &api, now), "60");
            calls(&api, "/asks", 1);
            runner.stop();
            assert_eq!(requests(&api, "/claims")[0].json()["card"], "other");
        } else {
            assert_eq!(pass(now, gate(), false, false), 1);
        }
        if offset < 900 {
            quiet(&rig, now);
        }
    }
    wake(&rig, since + 2200, SHIP, "ship", "start");
}

#[test]
fn an_unreadable_pass_does_not_restart_or_repeat_a_failed_start() {
    let rig = Rig::new();
    let pass = |offset, failure, room, pending, claimed| {
        let mut state = rig.basic(vec![lane("build", &["ready"], room, pending)]);
        if claimed {
            prior_start(&mut state.events, "build", rig.now - 10, "ready", 1);
        }
        let api = StandIn::start(move |req, _| {
            if req.path.split('?').next() == failure {
                return (403, problem("refused", "read failed"));
            }
            if req.path.ends_with("/starts") {
                return (409, problem("nothing_claimable", "try again"));
            }
            state.answer(req)
        });
        let runner = rig.run_with(at(&rig, &api, FIRST + offset), "60");
        calls(&api, "/health", 1);
        runner.stop();
        assert_eq!(
            requests(&api, "/starts").len(),
            usize::from(failure.is_none())
        );
        if let Some(path) = failure {
            // A refused cursor leaves the ordinary tail to try without it.
            assert_eq!(
                requests(&api, path).len(),
                if path == EVENTS { 2 } else { 1 }
            );
        }
    };
    pass(0, None, 1, 0, false);
    for (offset, path) in [(720, DEMAND), (780, BOARD), (840, EVENTS)] {
        pass(offset, Some(path), 1, 0, false);
    }
    quiet(&rig, FIRST + 899);
    pass(900, None, 1, 0, false);
    wake(&rig, FIRST, "ready", "build", "start");
    for (offset, path) in [(960, DEMAND), (1020, EVENTS), (1080, BOARD)] {
        pass(offset, Some(path), 1, 0, false);
        quiet(&rig, FIRST + offset);
    }
    pass(1140, None, 1, 0, false);
    quiet(&rig, FIRST + 1950);

    // Partial reads can still show that the seat went away or a claim landed.
    pass(2000, Some(EVENTS), 0, 0, false);
    assert!(rig.status()["blocked_starts"].is_null());
    pass(2100, None, 1, 0, false);
    quiet(&rig, FIRST + 2999);
    wake(&rig, FIRST + 2100, "ready", "build", "start");
    pass(3100, Some(EVENTS), 1, 1, false);
    assert!(rig.status()["blocked_starts"].is_null());
    pass(3200, None, 1, 0, false);
    pass(3300, Some(BOARD), 1, 0, true);
    assert!(rig.status()["blocked_starts"].is_null());
}

#[test]
fn a_claim_or_restore_restarts_the_same_cards_clock() {
    let rig = Rig::new();
    let pass = |offset, claimed, lineage: &'static str| {
        let mut state = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
        if claimed {
            prior_start(&mut state.events, "build", rig.now - 10, "ready", 1);
            state.events.push(release_event(4, rig.now, "ready", 1));
        }
        let api = StandIn::start(move |req, _| {
            if req.path.starts_with(EVENTS) {
                return (
                    200,
                    json!({"lineage":lineage,"page":"all","entries":state.events}).to_string(),
                );
            }
            if req.path.ends_with("/starts") {
                return (409, problem("nothing_claimable", "refused"));
            }
            state.answer(req)
        });
        let runner = rig.run_with(at(&rig, &api, FIRST + offset), "60");
        calls(&api, "/health", 1);
        runner.stop();
        assert_eq!(requests(&api, "/starts").len(), 1);
    };
    pass(0, false, "l-1");
    wake(&rig, FIRST, "ready", "build", "start");
    pass(1000, true, "l-1");
    quiet(&rig, FIRST + 1899);
    let claimed = wake(&rig, FIRST + 1000, "ready", "build", "start");
    assert_eq!(claimed["generation"], 1);
    pass(2000, true, "l-2");
    quiet(&rig, FIRST + 2899);
    let restored = wake(&rig, FIRST + 2000, "ready", "build", "start");
    assert_eq!(restored["lineage"], "l-2");
}

fn live_checks(rig: &Rig) -> fs::File {
    create(&rig.path("logs/ship"));
    let log = fs::File::create(rig.path("logs/ship/old-2.log")).unwrap();
    log.try_lock().unwrap();
    fs::write(
        rig.path("logs/ship/old-2.setup.step"),
        json!({"step":"checks","since":FIRST,"expected_head":"a".repeat(40)}).to_string(),
    )
    .unwrap();
    log
}

#[test]
fn waiting_for_a_motorcade_retires_starts_but_keeps_live_ships() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    let _worker = live_checks(&rig);
    let mut state = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
    prior_start(&mut state.events, "ship", rig.now - 10, SHIP, 1);
    let api = named::serve(move |req| match req.path.as_str() {
        "/health" => named::health("0.2.11"),
        BOARD => named::live(json!([named::card("A", "build")])),
        p if p.ends_with("/starts") => (409, problem("nothing_claimable", "refused")),
        _ => state.answer(req),
    });
    let runner = rig.run_with(at(&rig, &api, FIRST), "60");
    calls(&api, "/health", 1);
    runner.stop();
    assert_eq!(rig.status()["blocked_starts"][0]["card"], "ready");
    let board = api.hold(1, |r| r.path == BOARD);
    let named = rig.run_with_args(rig.cmd(&api), "60", &["--card", "A"]);
    calls(&api, BOARD, 2);
    let waiting = rig.run(&api, "60");
    until(|| rig.status()["waiting_at"].as_u64());
    assert!(rig.status()["blocked_starts"].is_null());
    wake(&rig, FIRST, SHIP, "ship", "checks");
    quiet(&rig, FIRST + 1000);
    waiting.stop();
    drop(board);
    named.stop();
    assert_eq!(requests(&api, "/starts").len(), 1);
    let resumed = rig.run_with(at(&rig, &api, FIRST + 1200), "60");
    calls(&api, "/starts", 2);
    resumed.stop();
    quiet(&rig, FIRST + 2099);
    wake(&rig, FIRST + 1200, "ready", "build", "start");
}

#[test]
fn a_dead_or_superseded_ship_cannot_speak_for_a_new_claim() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    let logs = rig.path("logs/ship");
    let old = live_checks(&rig);
    let successor = || {
        let log = fs::File::create(logs.join("old-4.log")).unwrap();
        log.try_lock().unwrap();
        log
    };
    let pass = |generations, cancel| {
        let mut state = rig.basic(vec![lane("ship", &[], 0, 0)]);
        for generation in 1..=generations {
            prior_start(&mut state.events, "ship", rig.now - 10, SHIP, generation);
        }
        if cancel {
            state
                .events
                .push(json!({"seq":6,"at":rig.now,"actor":"test","verb":"cancel",
                "event":{"verb":"cancel","card":SHIP,"dependents":"cancel","reason":"obsolete"},
                "receipt":{"kind":"cancelled","cards":[SHIP]}}));
        }
        let api = state.serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        runner.stop();
    };
    pass(1, false);
    assert!(poll(&rig, FIRST + 19, false, &["--stale", "20"]).contains("kind=yield"));
    assert!(poll(&rig, FIRST + 20, false, &["--stale", "20"]).contains("step=checks"));
    let next = successor();
    pass(2, false);
    let changed = json!({"step":"rules","since":FIRST,"expected_head":"b".repeat(40)});
    fs::write(logs.join("old-2.setup.step"), changed.to_string()).unwrap();
    quiet(&rig, FIRST + 900);
    drop(old);
    fs::write(
        logs.join("old-4.setup.step"),
        json!({"step":"checks","since":FIRST,"expected_head":"a".repeat(40)}).to_string(),
    )
    .unwrap();
    let wake = wake(&rig, FIRST, SHIP, "ship", "checks");
    assert_eq!(wake["launch"], "old-4");
    assert_eq!(wake["generation"], 2);
    drop(next);
    fs::write(logs.join("old-4.setup.step"), changed.to_string()).unwrap();
    quiet(&rig, FIRST + 901);
    let _live = successor();
    pass(2, true);
    assert!(logs.join("old-4.setup.cancelled").exists());
    quiet(&rig, FIRST + 902);
}

#[test]
fn closing_a_dead_ship_does_not_make_its_last_step_live() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    let worker = live_checks(&rig);
    let mut state = rig.basic(vec![lane("ship", &[], 0, 0)]);
    prior_start(&mut state.events, "ship", rig.now - 10, SHIP, 1);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with(SHIP) {
            return ship::gate(SHIP);
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    runner.stop();
    assert_eq!(rig.status()["ship_workers"][0]["launch"], "old-2");
    drop(worker);
    let read = api.hold(1, |r| r.path.ends_with(SHIP));
    let cleanup = rig.run(&api, "60");
    calls(&api, SHIP, 1);
    quiet(&rig, FIRST + 900);
    drop(read);
    cleanup.stop();
}

#[test]
fn two_loops_share_the_earliest_refused_start() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            return (409, problem("nothing_claimable", "try again"));
        }
        state.answer(req)
    });
    let other = "other.toml";
    fs::copy(rig.path("settings.toml"), rig.path(other)).unwrap();
    for (n, settings) in [other, "settings.toml"].into_iter().enumerate() {
        let cmd = at(&rig, &api, FIRST + n as u64 * 60);
        let runner = rig.run_with_settings(cmd, "60", settings, &[]);
        calls(&api, "/health", n + 1);
        runner.stop();
    }
    let both = ["--loop", other];
    let first = poll(&rig, FIRST + 900, false, &both);
    assert!(first.contains("since=2026-01-01T00:00:00Z"), "{first}");
    let later = poll(&rig, FIRST + 960, false, &both);
    assert!(later.contains("kind=yield"), "{later}");
}

#[test]
fn two_settings_paths_report_one_shared_ship_step_once() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    let _worker = live_checks(&rig);
    let mut state = rig.basic(vec![lane("ship", &[], 0, 0)]);
    prior_start(&mut state.events, "ship", rig.now - 10, SHIP, 1);
    let api = state.serve();
    create(&rig.path("beside"));
    let other = "beside/settings.toml";
    fs::write(
        rig.path(other),
        default_harnesses() + "[lanes.ship]\nceiling = 0\n",
    )
    .unwrap();
    for (n, settings) in ["settings.toml", other].into_iter().enumerate() {
        let runner = rig.run_with_settings(rig.cmd(&api), "60", settings, &[]);
        calls(&api, "/health", n + 1);
        runner.stop();
    }
    let beside: Value =
        serde_json::from_slice(&fs::read(rig.path("beside/settings.toml.status.json")).unwrap())
            .unwrap();
    assert_eq!(beside["ship_workers"][0]["launch"], "old-2");
    assert_eq!(rig.status()["ship_workers"], beside["ship_workers"]);
    let both = ["--loop", other];
    let first = poll(&rig, FIRST + 900, false, &both);
    assert!(first.contains("step=checks"), "{first}");
    for offset in [901, 902] {
        let next = poll(&rig, FIRST + offset, false, &both);
        assert!(next.contains("kind=yield"), "{next}");
    }
    fs::write(
        rig.path("logs/ship/old-2.setup.step"),
        json!({"step":"checks","since":FIRST+1000,"expected_head":"a".repeat(40)}).to_string(),
    )
    .unwrap();
    assert!(poll(&rig, FIRST + 1900, false, &both).contains("step=checks"));
    quiet(&rig, FIRST + 1901);
}

#[test]
fn a_lease_seen_to_have_lapsed_needs_no_lapse_event() {
    let rig = Rig::new();
    ship::configure(&rig, 1);
    ship::ship_capacity(&rig, 2);
    let _worker = live_checks(&rig);
    let mut state = rig.basic(vec![lane("ship", &["other"], 1, 0)]);
    prior_start(&mut state.events, "ship", rig.now - 90, "older", 3);
    let mut full = rig.basic(vec![lane("ship", &[], 0, 0)]);
    full.events.clone_from(&state.events);
    let mut view = expired_view(&state.events[1]["launch"], rig.now);
    view["line"]["lane"] = json!("ship");
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/older") {
            return (200, view.to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    runner.stop();
    assert_eq!(requests(&api, "/cards/older").len(), 1);
    assert!(requests(&api, "/starts").is_empty());
    quiet(&rig, FIRST + 900);

    // No candidate and no budget check on the next pass, even across a restart.
    let api = full.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    runner.stop();
    assert!(requests(&api, "/cards/older").is_empty());
    quiet(&rig, FIRST + 960);
}

#[test]
fn retry_and_green_delivery_wake_once_while_another_ship_advances() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    ship::ship_capacity(&rig, 2);
    ship::checkout_origin(&rig, "o/r.git");
    let work = rig.path("work");
    let head = commit(&work, &[("reviewed", "change")], "reviewed");
    sh(&work, &["push", "origin", "HEAD:refs/pull/7/head"]);
    let merge = commit(&work, &[], "merged");
    ship::queue(&rig.path("home"), "pr", &head, &merge);

    // Keep the next reply back at each boundary. No poll can advance the
    // worker while the test checks its step.
    tool(
        &rig.path("bin"),
        "gh",
        r#"
cd "$HOME" || exit 4
case "$(cat "../logs/ship/$CM_RUN_WORKER_LAUNCH.setup.card")" in
    *check*) gate=check ;;
    *) gate=ship ;;
esac
wait_for() {
    touch "at-$1"
    while test -d "$HOME" && ! test -f "$1"; do sleep .02; done
}
case "$*" in
    *"query Pull"*) op=pull ;;
    *"/rules/branches/"*) op=rules ;;
    "pr checks "*) op=checks ;;
    *"statuses/"*) op=status ;;
    *"mutation Enqueue"*) op=enqueue ;;
    *) op=unexpected ;;
esac
echo "$op" >> "$gate.calls"
n=$(grep -c "^$op$" "$gate.calls")
case "$gate-$op-$n" in
    check-pull-1) echo "private detail" >&2; exit 1 ;;
    check-pull-2) wait_for retry; echo "different failure" >&2; exit 1 ;;
    check-pull-3) wait_for recover ;;
    check-checks-1) echo '[{"name":"test","state":"IN_PROGRESS","bucket":"pending","link":""}]'; exit 8 ;;
    check-checks-2) echo unreadable >&2; exit 2 ;;
    check-checks-3) wait_for checks ;;
    check-pull-4) wait_for again; echo "unavailable again" >&2; exit 1 ;;
    check-pull-5) wait_for green ;;
    ship-pull-1) wait_for start-ship ;;
    ship-rules-1) echo unreadable >&2; exit 1 ;;
    ship-rules-2) wait_for rules ;;
    ship-pull-3) cat pr-queued; exit 0 ;;
    ship-pull-4) wait_for merge; cat pr-merged; exit 0 ;;
esac
case "$op" in
    pull) cat pr-open ;;
    rules) echo '[[]]' ;;
    checks) echo '[{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]' ;;
    status) echo '{}' ;;
    enqueue) echo '{"data":{"enqueuePullRequest":{"mergeQueueEntry":{"id":"E"}}}}' ;;
    *) exit 4 ;;
esac
"#,
    );
    let state = rig.basic(vec![lane("ship", &[CHECK, SHIP], 2, 0)]);
    let claimed_at = rig.now;
    let reviewed = head.clone();
    let now = FIRST;
    let api = StandIn::start({
        let state = RefCell::new(state);
        move |req, _| {
            let mut state = state.borrow_mut();
            let path = req.path.as_str();
            if path.ends_with("/claims") {
                let body = req.json();
                let card = body["card"].as_str().unwrap();
                let seq = state.events.len() as u64 + 1;
                let mut start = start_event(seq, "ship", claimed_at);
                start["launch"] = body["launch"].clone();
                state.events.extend([
                    start,
                    claim_event(seq + 1, "ship", claimed_at, &body["launch"], card, 1),
                ]);
                let (code, body) = ship::ship_claim(card, card, "o/r", &reviewed);
                let mut reply: Value = serde_json::from_str(&body).unwrap();
                if card == CHECK {
                    reply["card_kind"] = json!("check");
                }
                return (code, reply.to_string());
            }
            if path.ends_with("/landing") {
                return ship::marked(req);
            }
            if path.contains("/cards/") {
                return ship::gate(path.rsplit('/').next().unwrap());
            }
            if path.ends_with("/notes") || path.ends_with("/result") {
                let card = if path.contains(CHECK) { CHECK } else { SHIP };
                let receipt = if path.ends_with("/notes") {
                    json!({"kind":"noted","card":card})
                } else {
                    json!({"kind":"judged","card":card,"verdict":"accept"})
                };
                return (
                    200,
                    json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
                );
            }
            state.answer(req)
        }
    });
    let receipt = api.hold(1, |r| r.path.contains(CHECK) && r.path.ends_with("/result"));
    let shipped_receipt = api.hold(1, |r| r.path.contains(SHIP) && r.path.ends_with("/result"));
    let mut cmd = at(&rig, &api, now);
    cmd.env("CM_SHIP_MINUTE_MS", "300")
        .env("CM_TEST_EVERY_MS", "250");
    let runner = rig.run_with(cmd, "1");
    let wait = |name| until(|| rig.path(&format!("home/at-{name}")).exists().then_some(()));
    let go = |name| fs::write(rig.path(&format!("home/{name}")), "").unwrap();
    wait("retry");
    until(|| (rig.status()["ship_workers"].as_array()?.len() == 2).then_some(()));
    quiet(&rig, now + 300);
    go("retry");
    wait("recover");
    quiet(&rig, now + 899);
    let check = wake(&rig, now, CHECK, "ship", "pull");
    assert_eq!(check["reason"], "cannot read the pull request");
    assert_eq!(check["expected_head"], head);
    assert!(!check.to_string().contains("private"));
    quiet(&rig, now + 901);
    quiet(&rig, now + 902);
    assert!(requests(&api, "/result").is_empty());
    go("start-ship");
    wait("rules");
    let line = watch(&rig, now + 1802, false);
    for field in [
        "kind=blocked",
        "card=red~ship~1",
        "step=rules",
        "lane=ship",
        "since=2026-01-01T00:15:02Z",
        &format!("expected_head={head}"),
    ] {
        assert!(line.contains(field), "{line}");
    }
    go("rules");
    wait("merge");
    quiet(&rig, now + 2800);
    go("merge");
    let shipped = calls(&api, "/result", 1);
    assert_eq!(shipped[0].json()["merge_commit"], merge);
    wake(&rig, now + 2800, SHIP, "ship", "ship_verdict");
    drop(shipped_receipt);
    go("recover");
    wait("again");
    quiet(&rig, now + 4700);
    go("again");
    wait("green");
    wake(&rig, now + 4700, CHECK, "ship", "pull");
    assert_eq!(requests(&api, "/result").len(), 1);
    go("green");
    wait("checks");
    let checks = wake(&rig, now + 5600, CHECK, "ship", "checks");
    assert_eq!(checks["expected_head"], head);
    assert_eq!(checks["reason"], "cannot read the checks");
    assert_eq!(requests(&api, "/result").len(), 1);
    go("checks");
    let results = calls(&api, "/result", 2);
    assert_eq!(results[1].json()["verdict"], "accept");
    quiet(&rig, now + 7399);
    let passed = wake(&rig, now + 6500, CHECK, "ship", "check_verdict");
    assert_eq!(passed["expected_head"], head);
    assert_eq!(
        passed["reason"],
        "checks passed, awaiting the verdict receipt"
    );
    drop(receipt);
    until(|| {
        (!rig
            .path(&format!(
                "logs/ship/{}.setup.step",
                check["launch"].as_str().unwrap()
            ))
            .exists())
        .then_some(())
    });
    quiet(&rig, now + 8400);
    runner.stop();
    assert_eq!(requests(&api, "/result").len(), 2);
    assert_eq!(requests(&api, "/starts").len(), 2);
    assert_eq!(requests(&api, "/landing").len(), 1);
    assert_eq!(requests(&api, "/notes").len(), 2);
    let sequence = |gate| {
        fs::read_to_string(rig.path(&format!("home/{gate}.calls")))
            .unwrap()
            .lines()
            .collect::<Vec<_>>()
            .join(" ")
    };
    assert_eq!(
        sequence("check"),
        "pull pull pull rules checks pull pull rules checks checks pull rules"
    );
    assert_eq!(
        sequence("ship"),
        "pull rules rules checks pull rules status enqueue pull pull"
    );
}
