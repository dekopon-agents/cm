//! Exercise the standing loop's idle wait with the real worker and Git fixtures.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

fn waiting(request: &Request) -> bool {
    request.path.split('?').next() == Some(EVENTS_WAIT)
}

fn tips(rig: &Rig) -> usize {
    fs::read_to_string(rig.path("home/gh-calls"))
        .unwrap()
        .matches("query ReleaseTips")
        .count()
}

fn at(began: Instant, second: u64) {
    thread::sleep(Duration::from_secs(second).saturating_sub(began.elapsed()));
}

#[test]
fn remote_changes_share_the_floor_and_a_later_opening_starts_at_once() {
    openings(false);
}

#[test]
fn a_local_exit_and_remote_changes_share_one_full_pass() {
    openings(true);
}

fn openings(local: bool) {
    let rig = Rig::new();
    release::idle_rows(&rig, 1);
    drain::hold_workers(&rig);
    tool(&rig.path("bin"), "brew", "exit 1");
    let state = rig.basic(vec![]);
    if local {
        tool(
            &rig.path("bin"),
            "harness",
            &HARNESS.replace("$HOME/let-worker-finish", "let-worker-finish"),
        );
    }
    let changes = Arc::new(AtomicUsize::new(0));
    let remote = changes.clone();
    let api = StandIn::start(move |req, _| {
        let n = remote.load(Ordering::SeqCst);
        if waiting(req) {
            return (200, "true".into());
        }
        if events_read(req) {
            let mut rows = state.events.clone();
            for (i, verb) in ["submit", "verdict", "release", "create"]
                .iter()
                .take(n)
                .enumerate()
            {
                rows.push(json!({"seq":i+2,"at":100+i,"actor":"remote","verb":verb}));
            }
            return (
                200,
                json!({"lineage":"l-1","page":"all","entries":rows}).to_string(),
            );
        }
        if req.path == DEMAND {
            let cards = match n {
                0 if local => vec!["first"],
                3 => vec!["second"],
                4 => vec!["later"],
                _ => vec![],
            };
            return (200, json!({"lanes":[lane("build",&cards,1,0)]}).to_string());
        }
        state.answer(req)
    });
    let submit = api.hold(1, waiting);
    let later = api.hold(1, waiting);
    let _last = api.hold(1, waiting);
    let extra: &[&str] = if local { &[] } else { &["--refresh-from-brew"] };
    let began = Instant::now();
    let runner = rig.run_with_args(rig.cmd(&api), "60", extra);
    let finish = |index: usize| {
        let claim = calls(&api, "/claims", index + 1)[index].json();
        let launch = claim["launch"].as_str().unwrap();
        let tree = rig.path(&format!("trees.noindex/build/{launch}"));
        until(|| tree.join("worker-ready").exists().then_some(()));
        fs::write(tree.join("let-worker-finish"), "").unwrap();
    };
    calls(&api, EVENTS_WAIT, 1);
    at(began, 5);
    changes.store(1, Ordering::SeqCst);
    submit.send(()).unwrap();
    at(began, 7);
    changes.store(2, Ordering::SeqCst);
    at(began, 8);
    changes.store(3, Ordering::SeqCst);
    if local {
        finish(0);
        calls(&api, "/asks", 1);
    }
    assert_eq!(requests(&api, DEMAND).len(), 1);
    let count = 1 + usize::from(local);
    calls(&api, "/starts", count);
    assert!((10..16).contains(&began.elapsed().as_secs()));
    assert_eq!(
        calls(&api, "/claims", count)[count - 1].json()["card"],
        "second"
    );
    let next = calls(&api, EVENTS_WAIT, 2);
    assert_eq!(next[1].path, format!("{EVENTS_WAIT}?after=4&lineage=l-1"));
    assert_eq!(requests(&api, DEMAND).len(), 2);
    // The event wait can open before the background tip query runs.
    calls(&api, FACTS, count * 2);
    assert_eq!(tips(&rig), count);
    if !local {
        drain::held(&rig, &api);
        at(began, 22);
        let opened = Instant::now();
        changes.store(4, Ordering::SeqCst);
        later.send(()).unwrap();
        assert_eq!(calls(&api, "/claims", 2)[1].json()["card"], "later");
        assert!(opened.elapsed() < Duration::from_secs(5));
        calls(&api, EVENTS_WAIT, 3);
        assert_eq!(requests(&api, DEMAND).len(), 3);
        assert_eq!(tips(&rig), 1);
        drain::let_go(&rig);
    } else {
        finish(1);
    }
    calls(&api, "/asks", 2);
    runner.stop();
    assert_eq!(requests(&api, "/starts").len(), 2);
    assert_eq!(requests(&api, "/claims").len(), 2);
    assert_eq!(api.admissions().len(), 2);
}

fn slow_first_pass(rig: &Rig, api: &StandIn) -> (Runner, Instant) {
    let history = api.hold(1, events_read);
    let began = Instant::now();
    let runner = rig.run(api, "60");
    calls(api, EVENTS, 1);
    thread::sleep(Duration::from_secs(6));
    history.send(()).unwrap();
    calls(api, EVENTS, 2);
    let reads: Vec<_> = api
        .requests()
        .into_iter()
        .filter(|req| events_read(req) || req.path == DEMAND)
        .map(|req| req.path)
        .collect();
    assert_eq!(
        reads,
        [EVENTS, DEMAND, &format!("{EVENTS}?after=1&lineage=oak")]
    );
    let waits = calls(api, EVENTS_WAIT, 1);
    assert_eq!(waits[0].path, format!("{EVENTS_WAIT}?after=1&lineage=oak"));
    (runner, began)
}

#[test]
fn a_gate_opening_during_the_first_wait_after_slow_history_starts_once() {
    let rig = Rig::new();
    drain::hold_workers(&rig);
    let state = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
    let gate = Arc::new(AtomicBool::new(false));
    let remote = gate.clone();
    let api = StandIn::start(move |req, _| {
        let opened = remote.load(Ordering::SeqCst);
        if waiting(req) {
            return (200, req.path.contains("after=1").to_string());
        }
        if req.path == DEMAND && !opened {
            return (200, json!({"lanes":[lane("build",&[],1,0)]}).to_string());
        }
        if events_read(req) {
            let page = if req.path == EVENTS {
                json!({"lineage":"oak","page":"all","entries":state.events})
            } else if opened && req.path.contains("after=1") {
                json!({"lineage":"oak","page":"after","entries":[
                    {"seq":2,"at":2,"actor":"reader","verb":"verdict","opened":["ready"]}]})
            } else {
                json!({"lineage":"oak","page":"after","entries":[]})
            };
            return (200, page.to_string());
        }
        state.answer(req)
    });
    let wake = api.hold(1, waiting);
    let (runner, began) = slow_first_pass(&rig, &api);
    gate.store(true, Ordering::SeqCst);
    wake.send(()).unwrap();
    calls(&api, DEMAND, 2);
    assert!(began.elapsed() >= Duration::from_secs(10));
    assert_eq!(calls(&api, "/claims", 1)[0].json()["card"], "ready");
    assert!(began.elapsed() < Duration::from_secs(60));
    drain::held(&rig, &api);
    let waits = calls(&api, EVENTS_WAIT, 2);
    assert_eq!(waits[1].path, format!("{EVENTS_WAIT}?after=2&lineage=oak"));
    assert_eq!(requests(&api, DEMAND).len(), 2);
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert_eq!(requests(&api, "/claims").len(), 1);
    drain::let_go(&rig);
    calls(&api, "/asks", 1);
    runner.stop();
}

#[test]
fn changes_on_both_sides_of_the_tail_survive_until_idle_and_a_restore_replaces_history() {
    opening_before_tail(false);
}

#[test]
fn a_claim_after_fresh_demand_prevents_starting_the_newly_opened_card() {
    opening_before_tail(true);
}

fn opening_before_tail(taken: bool) {
    let rig = Rig::new();
    drain::hold_workers(&rig);
    let state = rig.basic(vec![]);
    let now = rig.now;
    let demands = Cell::new(0);
    let opened = Cell::new(false);
    let restored = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let cards = match demands.get() {
                0 => vec![],
                1 => vec!["ready"],
                // A different worker took the newly opened card.
                _ => vec![],
            };
            demands.set(demands.get() + 1);
            return (200, json!({"lanes":[lane("build",&cards,1,0)]}).to_string());
        }
        if req.path == BOARD && demands.get() == 2 {
            // A second gate opens after the second tail, during this pass.
            opened.set(true);
        }
        if events_read(req) {
            let page = if demands.get() == 0 {
                json!({"lineage":"oak","page":"all","entries":state.events})
            } else if demands.get() == 1 && req.path.contains("after=1") {
                // A verdict between demand and its tail.
                json!({"lineage":"oak","page":"after","entries":[
                    {"seq":2,"at":2,"actor":"reader","verb":"verdict","opened":["ready"]}]})
            } else if taken && demands.get() == 2 {
                let start = start_event(3, "build", now);
                let claim = claim_event(4, "build", now, &start["launch"], "ready", 1);
                json!({"lineage":"oak","page":"after","entries":[start, claim]})
            } else if !restored.get() {
                json!({"lineage":"oak","page":"after","entries":[]})
            } else {
                json!({"lineage":"ash","page":"all","entries":[
                    claim_event(1,"build",1,&json!("remote"),"taken",1)]})
            };
            return (200, page.to_string());
        }
        if waiting(req) {
            let first = req.path == format!("{EVENTS_WAIT}?after=1&lineage=oak");
            let second = opened.get() && req.path == format!("{EVENTS_WAIT}?after=2&lineage=oak");
            // Restore and a remote claim win the race with fresh demand.
            if second {
                restored.set(true);
            }
            return (200, (first || second).to_string());
        }
        state.answer(req)
    });
    let restore = api.hold(2, waiting);
    let (runner, began) = slow_first_pass(&rig, &api);
    let waits = calls(&api, EVENTS_WAIT, 2);
    assert!((10..60).contains(&began.elapsed().as_secs()));
    assert_eq!(waits[1].path, format!("{EVENTS_WAIT}?after=2&lineage=oak"));
    let pages = requests(&api, EVENTS);
    assert_eq!(pages[2].path, format!("{EVENTS}?after=2&lineage=oak"));
    assert_eq!(pages[3].path, pages[2].path);
    if taken {
        runner.stop();
        assert_eq!(requests(&api, DEMAND).len(), 2);
        assert!(requests(&api, "/starts").is_empty());
        assert!(requests(&api, "/claims").is_empty());
        return;
    }
    assert_eq!(calls(&api, "/claims", 1)[0].json()["card"], "ready");
    drain::held(&rig, &api);
    restore.send(()).unwrap();
    let waits = calls(&api, EVENTS_WAIT, 3);
    assert_eq!(waits[2].path, format!("{EVENTS_WAIT}?after=1&lineage=ash"));
    let pages = requests(&api, EVENTS);
    assert_eq!(pages[4].path, format!("{EVENTS}?after=2&lineage=oak"));
    assert_eq!(pages[5].path, format!("{EVENTS}?after=1&lineage=ash"));
    assert_eq!(requests(&api, DEMAND).len(), 3);
    assert_eq!(requests(&api, BOARD).len(), 3);
    assert_eq!(requests(&api, "/starts").len(), 1);
    drain::let_go(&rig);
    calls(&api, "/asks", 1);
    runner.stop();
}

#[test]
fn stop_and_drain_cancel_an_outstanding_read_without_starting() {
    for signal in ["INT", "TERM"] {
        let rig = Rig::new();
        let state = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
        let first = Cell::new(true);
        let api = StandIn::start(move |req, _| {
            if req.path == DEMAND && first.replace(false) {
                return (200, json!({"lanes":[]}).to_string());
            }
            if waiting(req) {
                return (200, "true".to_owned());
            }
            state.answer(req)
        });
        let held = api.hold(1, waiting);
        let runner = rig.run(&api, "60");
        calls(&api, EVENTS_WAIT, 1);
        runner.signal(signal);
        let log = text(&runner.finish()).1;
        drop(held);
        assert_eq!(requests(&api, EVENTS_WAIT).len(), 1);
        assert_eq!(
            requests(&api, DEMAND).len(),
            if signal == "TERM" { 2 } else { 1 },
            "{log}"
        );
        assert!(requests(&api, "/starts").is_empty());
    }
}

#[test]
fn a_disconnect_does_not_spin_or_delay_the_timer() {
    let rig = Rig::new();
    let state = rig.basic(vec![]);
    let api = StandIn::start_with(move |req, _| {
        if waiting(req) {
            return Reply::Disconnect;
        }
        state.answer(req).into()
    });
    let began = Instant::now();
    let runner = rig.run(&api, "12");
    calls(&api, EVENTS_WAIT, 1);
    calls(&api, DEMAND, 2);
    let log = text(&runner.stop()).1;
    assert!((12..18).contains(&began.elapsed().as_secs()), "{log}");
    assert_eq!(requests(&api, EVENTS_WAIT).len(), 1);
    assert!(log.contains("waiting for events"), "{log}");
}

#[test]
fn the_motorcade_still_holds_a_dispatch_woken_by_events() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && first.replace(false) {
            return (200, json!({"lanes":[]}).to_string());
        }
        if waiting(req) {
            return (200, "true".into());
        }
        state.answer(req)
    });
    let wake = api.hold(1, waiting);
    let runner = rig.run(&api, "60");
    calls(&api, EVENTS_WAIT, 1);
    let lock = fs::File::open(rig.path("state/cm/demo/passes.lock")).unwrap();
    lock.lock().unwrap();
    wake.send(()).unwrap();
    until(|| rig.status()["waiting_at"].as_u64());
    runner.stop();
    assert_eq!(requests(&api, DEMAND).len(), 1);
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn bursts_leave_the_same_minute_of_maintenance_after_a_local_exit() {
    let runs = [false, true].map(|burst| {
        let (rig, _, _) = release::counted(1, &["card/demo/change"]);
        drain::hold_workers(&rig);
        let mut parked = lane("ship", &[], 1, 0);
        parked["outside"] = json!({"waiting":[{"met":false,"pull":ship::PULL}]});
        let state = rig.basic(vec![parked]);
        let waits = Cell::new(0);
        let api = StandIn::start(move |req, _| {
            if waiting(req) {
                waits.set(waits.get() + 1);
                // Even a refused wait must let the first worker's exit through.
                if waits.get() == 1 {
                    return (503, problem("store", "wait unavailable"));
                }
                return (200, (burst && waits.get() <= 6).to_string());
            }
            if req.path == DEMAND && waits.get() == 0 {
                return (
                    200,
                    json!({"lanes":[lane("build",&["first"],1,0)]}).to_string(),
                );
            }
            if req.path == FACTS && req.method == "PUT" {
                return (200, state.demand.to_string());
            }
            if req.path == "/hook" {
                return (200, "ok".to_owned());
            }
            state.answer(req)
        });
        fs::write(rig.path("hook-url"), format!("{}/hook\n", api.url)).unwrap();
        // Hold the quiet read for its normal 50 seconds. In the busy loop
        // open the last gate just before the scheduled pass.
        let hold = api.hold(if burst { 6 } else { 2 }, waiting);
        let mut cmd = rig.git_wrapper(
            &api,
            r#"case "$*" in *ls-tree*) echo scan >> "$HOME/scans" ;; esac"#,
        );
        cmd.env("CM_TEST_AGAIN_SECONDS", "0");
        let runner = rig.run_with(cmd, "60");
        drain::held(&rig, &api);
        calls(&api, EVENTS_WAIT, 1);
        drain::let_go(&rig);
        (rig, api, runner, hold)
    });
    for (rig, api, _, _) in &runs {
        calls(api, EVENTS_WAIT, 2);
        calls(api, LOOP, 2);
        assert_eq!(requests(api, DEMAND).len(), 2);
        let file = rig.path("state/cm/demo/cleanup.lock");
        let lock = fs::File::open(&file).unwrap();
        lock.lock().unwrap();
        fs::remove_file(file).unwrap();
    }
    let began = Instant::now();
    at(began, 53);
    let [(_, quiet, _, _), (_, busy, _, last)] = &runs;
    // The timeout re-arms before the minute ends, even without any hints.
    assert_eq!(requests(quiet, EVENTS_WAIT).len(), 3);
    assert_eq!(requests(busy, EVENTS_WAIT).len(), 6);
    last.send(()).unwrap();
    calls(busy, EVENTS_WAIT, 7);
    for (rig, api, _, _) in &runs {
        assert!(!rig.path("state/cm/demo/cleanup.lock").exists());
        assert_eq!(requests(api, UNREGISTERED).len(), 2);
        assert_eq!(requests(api, FACTS).len(), 4);
        assert_eq!(tips(rig), 2);
    }
    let [quiet, busy] = runs.map(|(rig, api, runner, _hold)| {
        calls(&api, LOOP, 3);
        calls(&api, FACTS, 6);
        assert!(began.elapsed() < Duration::from_secs(65));
        let log = text(&runner.stop()).1;
        assert!(log.contains("wait unavailable"), "{log}");
        assert!(rig.path("state/cm/demo/cleanup.lock").exists());
        for path in [UNREGISTERED, "/health", LOOP] {
            assert_eq!(requests(&api, path).len(), 3, "{path}: {log}");
        }
        assert_eq!(requests(&api, FACTS).len(), 6);
        assert_eq!(requests(&api, "/starts").len(), 1);
        assert_eq!(tips(&rig), 3);
        let gh = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
        assert_eq!(gh.matches("workflow run ").count(), 1, "{gh}");
        let mut lines: Vec<_> = gh.lines().map(str::to_owned).collect();
        lines.sort();
        let scans = fs::read_to_string(rig.path("home/scans")).unwrap();
        (requests(&api, DEMAND).len(), (lines, scans))
    });
    assert_eq!(quiet.0, 3);
    assert_eq!(busy.0, 7);
    assert_eq!(quiet.1, busy.1);
}

#[test]
fn hints_neither_split_nor_combine_the_maintenance_due_on_exits() {
    // At 10 a hint starts a dispatch in both loops. In the first, the 14s
    // boundary groups both exits at 24. In the second the exit at 13 must
    // bring maintenance forward immediately, and the next one to 23.
    let runs = ["14", "60"].map(|every| {
        let rig = Rig::new();
        release::idle_rows(&rig, 1);
        drain::hold_workers(&rig);
        tool(
            &rig.path("bin"),
            "harness",
            &HARNESS.replace("$HOME/let-worker-finish", "let-worker-finish"),
        );
        let state = rig.basic(vec![lane("build", &["first", "second"], 2, 0)]);
        let first = Cell::new(true);
        let api = StandIn::start(move |req, _| {
            if waiting(req) {
                return (200, first.replace(false).to_string());
            }
            state.answer(req)
        });
        let mut cmd = rig.cmd(&api);
        cmd.env("CM_TEST_AGAIN_SECONDS", "0");
        let began = Instant::now();
        let runner = rig.run_with(cmd, every);
        let trees = calls(&api, "/claims", 2)
            .into_iter()
            .map(|request| {
                let claim = request.json();
                let launch = claim["launch"].as_str().unwrap();
                let tree = rig.path(&format!("trees.noindex/build/{launch}"));
                until(|| tree.join("worker-ready").exists().then_some(()));
                tree
            })
            .collect::<Vec<_>>();
        (rig, api, runner, began, trees)
    });
    let finish = |i: usize, n: usize, when| {
        let (_, api, _, began, trees) = &runs[i];
        at(*began, when);
        fs::write(trees[n].join("let-worker-finish"), "").unwrap();
        calls(api, "/asks", n + 1);
    };
    for (_, api, _, _, _) in &runs {
        calls(api, DEMAND, 2);
    }
    finish(1, 0, 13);
    finish(0, 0, 17);
    finish(1, 1, 19);
    finish(0, 1, 21);
    for (rig, api, _, _, _) in &runs {
        assert_eq!(tips(rig), 2);
        assert_eq!(requests(api, UNREGISTERED).len(), 2);
    }
    for (rig, api, runner, began, _) in runs {
        at(began, 26);
        runner.stop();
        assert_eq!(requests(&api, LOOP).len(), 3);
        assert_eq!(requests(&api, UNREGISTERED).len(), 3);
        assert_eq!(tips(&rig), 3);
        assert_eq!(requests(&api, "/starts").len(), 2);
    }
}

#[test]
fn scheduled_facts_can_request_a_fresh_dispatch_without_an_event() {
    let rig = Rig::new();
    let mut parked = lane("ship", &[], 1, 0);
    parked["outside"] = json!({"waiting":[{"met":false,"pull":ship::PULL}]});
    let state = rig.basic(vec![parked]);
    let first = Cell::new(true);
    let reports = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if waiting(req) {
            return (200, first.replace(false).to_string());
        }
        if req.path == FACTS && req.method == "PUT" {
            reports.set(reports.get() + 1);
            if reports.get() == 2 {
                return (
                    200,
                    json!({"lanes":[lane("ship", &["waiting"], 1, 0)]}).to_string(),
                );
            }
            return (200, state.demand.to_string());
        }
        if req.path == DEMAND && reports.get() >= 2 {
            // Another worker took the ship gate before the floor expired.
            return (
                200,
                json!({"lanes":[lane("build", &["fresh"], 1, 0)]}).to_string(),
            );
        }
        state.answer(req)
    });
    let began = Instant::now();
    let runner = rig.run(&api, "15");
    calls(&api, FACTS, 4);
    assert_eq!(requests(&api, DEMAND).len(), 2);
    assert!(requests(&api, "/starts").is_empty());
    assert_eq!(calls(&api, "/claims", 1)[0].json()["card"], "fresh");
    assert!((20..26).contains(&began.elapsed().as_secs()));
    calls(&api, "/asks", 1);
    runner.stop();
    assert_eq!(requests(&api, FACTS).len(), 4);
    assert_eq!(requests(&api, "/starts").len(), 1);
}

#[test]
fn a_failed_cursor_leaves_the_tail_and_admission_to_the_normal_pass() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
    let before = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            before.set(false);
        }
        if events_read(req) && before.get() {
            return (503, problem("store", "cursor unavailable"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert!(log.contains("cursor unavailable"), "{log}");
    let reads = requests(&api, EVENTS);
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[1].path, EVENTS);
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert!(requests(&api, EVENTS_WAIT).is_empty());
}

#[test]
fn a_stalled_optional_tail_with_saved_history_gives_up_after_five_seconds() {
    let rig = Rig::new();
    let state = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if waiting(req) {
            return (200, "true".into());
        }
        state.answer(req)
    });
    let _stalled = api.hold(3, events_read);
    let runner = rig.run(&api, "60");
    calls(&api, EVENTS, 3);
    let held = Instant::now();
    calls(&api, DEMAND, 2);
    assert!((4..9).contains(&held.elapsed().as_secs()));
    let pages = calls(&api, EVENTS, 4);
    assert_eq!(pages[2].path, format!("{EVENTS}?after=1&lineage=l-1"));
    assert_eq!(pages[3].path, pages[2].path);
    let log = text(&runner.stop()).1;
    assert!(log.contains("reading events before demand"), "{log}");
}
