//! The loop owns the start. The detached ship owns the claim and queue wait.
use super::*;

const GATE: &str = "change~ship~1";
const START: &str = "/ship/starts";
const CLAIM: &str = "/ship/claims";

fn configure(rig: &Rig, ceiling: usize) {
    token(&rig.path("tokens"), "demo", "work", Some("ship"));
    rig.settings(
        &(default_harnesses()
            + &rig.lane_settings("build", "")
            + &format!(
                r#"
[lanes.ship]
checkout = "work"
logs = "logs/ship"
ceiling = {ceiling}
"#
            )),
    );
}

fn claim(head: &str) -> (u16, String) {
    let reply = json!({"kind":"claimed", "repeated":false, "claim":"claim-gate", "card":GATE,
        "card_kind":"ship", "generation":1, "lease_until":4_000_000_000u64, "pins":[],
        "target":{"repository":"o/r", "branch":"card/demo/change"},
        "judges":{"kind":"pull", "head":head, "patch":"0".repeat(40),
            "pull":"https://forge.example.invalid/o/r/pull/7"}});
    (200, reply.to_string())
}

fn gate() -> (u16, String) {
    let view = json!({
        "detail":{"counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
            "edits":0,"generation":1,"notes":[],"submissions":0,
            "role":{"kind":"after","gate":"ship","stage":2,"submission":1,"pin":1,"moves":0,
                "read":{"kind":"patch","patch":"0".repeat(40)}},
            "seat":{"band":"gate","position":1},"standing":{"kind":"planned"}},
        "line":{"card":GATE,"lane":"ship","stale":[],"state":"planned","waits_on":[]},
        "history":[],"lineage":"l-1"
    });
    (200, view.to_string())
}

#[test]
fn queued_ship_allows_model_work_and_reports_after_interrupt() {
    let rig = Rig::new();
    configure(&rig, 2);
    let work = rig.path("work");
    create(&rig.path("o"));
    std::os::unix::fs::symlink(rig.path("origin.git"), rig.path("o/r.git")).unwrap();
    sh(
        &work,
        &[
            "remote",
            "set-url",
            "origin",
            rig.path("o/r.git").to_str().unwrap(),
        ],
    );
    let head = commit(&work, &[("reviewed", "change")], "reviewed");
    sh(&work, &["push", "origin", "HEAD:refs/pull/7/head"]);
    let merge = commit(&work, &[], "merged");
    let mut pull = json!({"id":"PR","state":"OPEN","mergeable":"MERGEABLE","baseRefName":"main",
        "headRefOid":head,"isMergeQueueEnabled":true,"mergeCommit":null,
        "mergeQueueEntry":null,"timelineItems":{"nodes":[]}});
    let save = |file: &str, pull: &Value| {
        let reply = json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":pull}}});
        fs::write(rig.path(file), reply.to_string()).unwrap();
    };
    save("home/open", &pull);
    pull["mergeQueueEntry"] =
        json!({"id":"E","state":"QUEUED","headCommit":{"oid":head},"enqueuer":{"login":"bot"}});
    save("home/queued", &pull);
    pull["state"] = json!("MERGED");
    pull["mergeQueueEntry"] = Value::Null;
    pull["mergeCommit"] = json!({"oid":merge});
    save("home/merged", &pull);
    tool(
        &rig.path("bin"),
        "gh",
        r#"
case "$*" in
  *"query Pull"*)
    if test -e "$HOME/finish"; then cat "$HOME/merged"
    elif test -e "$HOME/enqueued"; then touch "$HOME/waiting"; cat "$HOME/queued"
    else cat "$HOME/open"; fi ;;
  "pr checks "*) echo '[{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]' ;;
  *"mutation Enqueue"*) echo '{"data":{"enqueuePullRequest":{"mergeQueueEntry":{"id":"E"}}}}'
    touch "$HOME/enqueued" ;;
  *"statuses/"*) echo '{}' ;;
  *) exit 4 ;;
esac
"#,
    );
    let state = rig.basic(vec![
        lane("build", &["later"], 1, 0),
        lane("ship", &[GATE, "next~ship~1"], 0, 0),
    ]);
    let waiting = rig.path("home/waiting");
    let api = StandIn::start(move |req, _| {
        match req.path.as_str() {
            DEMAND if !waiting.exists() => {
                let row = if state.starts.borrow().is_empty() {
                    lane("ship", &[GATE, "next~ship~1"], 1, 0)
                } else {
                    lane("ship", &[GATE, "next~ship~1"], 1, 1)
                };
                return (200, json!({"lanes":[row]}).to_string());
            }
            path if path.ends_with(CLAIM) => return claim(&head),
            path if path.contains("/cards/") => return gate(),
            path if path.ends_with("/notes") => {
                return (
                    200,
                    json!({"repeated":false,
                "receipt":{"kind":"noted","card":GATE},"opened":[]})
                    .to_string(),
                );
            }
            path if path.ends_with("/result") => {
                return (
                    200,
                    json!({"repeated":false,
                "receipt":{"kind":"judged","card":GATE,"verdict":"accept"},"opened":[]})
                    .to_string(),
                );
            }
            _ => {}
        }
        state.answer(req)
    });
    let mut command = rig.cmd(&api);
    command.env("CM_SHIP_MINUTE_MS", "200");
    let runner = rig.run_with(command, "1");
    calls(&api, "/asks", 1);
    let out = runner.stop();
    assert!(requests(&api, "/result").is_empty());
    fs::write(rig.path("home/finish"), "").unwrap();
    let result = calls(&api, "/result", 1)[0].json();
    assert_eq!(result["verdict"], "accept");
    assert_eq!(result["merge_commit"], merge);
    assert_eq!(requests(&api, START).len(), 1, "{:?}", text(&out));
    assert_eq!(requests(&api, CLAIM).len(), 1);
    let start = requests(&api, START)[0].json();
    let launch = start["launch"].as_str().unwrap();
    assert_eq!(
        requests(&api, CLAIM)[0].json(),
        json!({"launch":launch, "card":GATE})
    );
    assert_eq!(requests(&api, "/build/claims")[0].json()["card"], "later");
    let log = fs::read_to_string(rig.path(&format!("logs/ship/{launch}.log"))).unwrap();
    assert!(
        log.contains(&format!("claimed {GATE} as launch {launch}")),
        "{log}"
    );
    assert!(!text(&out).0.contains("ship: claimed"));
}

#[test]
fn missing_settings_and_pauses_are_distinct_notices() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("ship", &[GATE], 1, 0)]);
    let passes = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == BOARD {
            passes.set(passes.get() + 1);
            if matches!(passes.get(), 1 | 4) {
                return (
                    200,
                    board(json!([{"lane":"ship","paused":true}])).to_string(),
                );
            }
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 4);
    let stderr = text(&runner.stop()).1;
    let held = stderr
        .lines()
        .filter(|line| line.contains("ship held"))
        .collect::<Vec<_>>();
    assert_eq!(held.len(), 3, "{stderr}");
    assert!(held[0].contains("paused"));
    assert!(held[1].contains("checkout and logs"));
    assert!(held[2].contains("paused"));
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn configured_ship_obeys_pause_fault_pending_capacity_and_hourly_ceiling() {
    let rig = Rig::new();
    configure(&rig, 1);
    for hold in ["pause", "fault", "pending", "full", "waste"] {
        let mut state = rig.basic(vec![lane(
            "ship",
            &[GATE, "other~ship~1"],
            u32::from(hold != "full"),
            u32::from(hold == "pending"),
        )]);
        if hold == "fault" {
            for seq in 2..5 {
                state.events.push(start_event(seq, "ship", rig.now - 601));
            }
        }
        if hold == "waste" {
            wasted_start(&mut state.events, "ship", rig.now - 10, 1);
        }
        let api = StandIn::start(move |req, _| {
            if req.path == BOARD && hold == "pause" {
                return (
                    200,
                    board(json!([{"lane":"ship","paused":true}])).to_string(),
                );
            }
            state.answer(req)
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let stderr = text(&runner.stop()).1;
        assert!(requests(&api, START).is_empty(), "{hold}: {stderr}");
        assert!(!stderr.contains("settings:"), "{stderr}");
        match hold {
            "fault" => assert_eq!(requests(&api, "/faults").len(), 1),
            "pause" => assert!(stderr.contains("lane is paused"), "{stderr}"),
            "waste" => assert!(stderr.contains("hourly ceiling 1"), "{stderr}"),
            _ => {}
        }
    }
    assert!(!rig.path("home/gauge-calls").exists());
}

#[test]
fn wrong_repository_releases_setup_and_holds_before_retry() {
    let rig = Rig::new();
    configure(&rig, 3);
    sh(
        &rig.path("work"),
        &["remote", "set-url", "origin", "/o/other.git"],
    );
    tool(&rig.path("bin"), "gh", "touch \"$HOME/unexpected\"; exit 4");
    let state = rig.basic(Vec::new());
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        DEMAND => (
            200,
            json!({"lanes":[lane("ship", &[GATE], 1, 0)]}).to_string(),
        ),
        path if path.ends_with(CLAIM) => claim(&state.base),
        _ => state.answer(req),
    });
    let runner = rig.run(&api, "1");
    let first = calls(&api, "/release", 1)[0].json();
    assert_eq!(first["setup"], true);
    let why = first["reason"].as_str().unwrap();
    assert!(
        why.contains("origin is o/other") && why.contains("repository o/r"),
        "{why}"
    );
    calls(&api, "/health", 2);
    assert_eq!(requests(&api, START).len(), 1);
    calls(&api, "/release", 2);
    let stderr = text(&runner.stop()).1;
    assert!(stderr.contains(why), "{stderr}");
    // Replay both released claims after a restart. The ceiling still has a slot,
    // so only the recorded setup failures can prevent an immediate third start.
    let mut replay = rig.basic(vec![lane("ship", &[GATE], 1, 0)]);
    for (index, start) in requests(&api, START).iter().enumerate() {
        let seq = replay.events.len() as u64 + 1;
        let generation = index as u64 + 1;
        let mut event = start_event(seq, "ship", rig.now);
        event["launch"] = start.json()["launch"].clone();
        let claimed = claim_event(seq + 1, "ship", rig.now, &event["launch"], GATE, generation);
        replay.events.extend([
            event,
            claimed,
            release_event(seq + 2, rig.now, GATE, generation),
        ]);
    }
    let replay = replay.serve();
    let restarted = rig.run(&replay, "60");
    calls(&replay, "/health", 1);
    let stderr = text(&restarted.stop()).1;
    assert!(stderr.contains(why), "{stderr}");
    assert!(requests(&replay, START).is_empty());
    assert!(api.requests().iter().all(|r| !r.path.contains("/cards/")));
    assert!(!rig.path("home/unexpected").exists());
    assert!(!rig.path("home/gauge-calls").exists());
}
