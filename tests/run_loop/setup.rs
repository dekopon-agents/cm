//! The running loop observes worker setup before the harness or report ends.

use std::os::unix::fs::symlink;

use super::*;

#[test]
fn the_loop_holds_for_setup_failures_then_recovers_after_a_success() {
    let rig = Rig::new();
    let origin = rig.path("origin.git");
    let mapped = rig.path("mapped.git");
    repositories::settings(&rig, &format!("\"a/x\" = {mapped:?}"));
    let state = rig.basic(Vec::new());
    let starts = Cell::new(0);
    let claims = Cell::new(0);
    let releases = Cell::new(0);
    let asks = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let cards = if releases.get() < 4 && releases.get() + asks.get() == starts.get() {
                &["bug"][..]
            } else {
                &[]
            };
            return (
                200,
                json!({"lanes": [lane("build", cards, 1, 0)]}).to_string(),
            );
        }
        if req.path.ends_with("/starts") {
            starts.set(starts.get() + 1);
        }
        if req.path.ends_with("/claims") {
            let sequence = claims.get() + 1;
            claims.set(sequence);
            if sequence == 4 {
                symlink(&origin, &mapped).unwrap();
            }
            let target = repositories::target("bug", "a/x");
            let mut claimed = repositories::reply("bug", "bug", Some(target), None);
            claimed["claim"] = json!(format!("claim-{sequence}"));
            return (200, claimed.to_string());
        }
        if req.path.ends_with("/release") {
            assert_eq!(req.json()["setup"], true);
            releases.set(releases.get() + 1);
        }
        if req.path.ends_with("/asks") {
            fs::remove_file(&mapped).unwrap();
            asks.set(asks.get() + 1);
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/release", 4);
    calls(&api, "/asks", 1);
    // The next pass observes the new failure after the successful setup.
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 1);
    let out = runner.stop();
    let stderr = text(&out).1;
    let holds = stderr
        .lines()
        .filter(|line| line.starts_with("cm run: hold: build: setup failing "))
        .collect::<Vec<_>>();
    assert!(holds.len() >= 2, "{stderr}");
    assert!(
        holds
            .iter()
            .all(|line| line.contains("(3 in a row):") && line.contains("git clone")),
        "{stderr}"
    );
    assert!(requests(&api, "/faults").is_empty());
    let mut pass = 0;
    let mut start_passes = Vec::new();
    for req in api.requests() {
        if req.path == DEMAND {
            pass += 1;
        } else if req.path.ends_with("/starts") {
            start_passes.push(pass);
        }
    }
    assert_eq!(start_passes.len(), 5, "{start_passes:?}");
    assert!(start_passes[3] >= start_passes[2] + 2, "{start_passes:?}");
    // The successful fourth launch ends the streak even though a later launch fails again.
    assert_eq!(
        holds.len(),
        (start_passes[4] - start_passes[2] - 1) as usize,
        "{stderr}"
    );
}

#[test]
fn legacy_clone_failures_leave_pending_slots_and_the_watchdog_alone_after_restart() {
    let rig = Rig::new();
    let origin = rig.path("origin.git");
    let unavailable = rig.path("unavailable.git");
    let state = rig.basic(Vec::new());
    fs::rename(&origin, &unavailable).unwrap();
    let now = rig.now;
    let starts = RefCell::new(Vec::<Value>::new());
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            let mut starts = starts.borrow_mut();
            let mut event = start_event(starts.len() as u64 + 2, "build", now);
            event["launch"] = req.json()["launch"].clone();
            starts.push(event);
        }
        if req.path == DEMAND {
            return (
                200,
                json!({"lanes": [
                    lane("build", &["card-1"], 1, starts.borrow().len() as u32),
                ]})
                .to_string(),
            );
        }
        if req.path == EVENTS {
            return (
                200,
                json!({"lineage": "l-1", "page": "all", "entries": *starts.borrow()}).to_string(),
            );
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/starts", 6);
    runner.stop();
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 6);
    assert!(requests(&api, "/claims").is_empty());
    assert!(requests(&api, "/release").is_empty());

    // On restart the API still sees the starts that made no claims. Age them
    // past the watchdog threshold, within the hourly budget's window, and recover the origin.
    fs::rename(&unavailable, &origin).unwrap();
    let mut restarted = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    for (index, start) in starts.iter().enumerate() {
        let mut event = start_event(index as u64 + 2, "build", now - 900);
        event["launch"] = start.json()["launch"].clone();
        restarted.events.push(event);
    }
    let api = restarted.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 1);
    runner.stop();
    assert!(requests(&api, "/faults").is_empty());
    assert_eq!(requests(&api, "/starts").len(), 1);
}
