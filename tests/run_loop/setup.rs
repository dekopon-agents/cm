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
    let starts = RefCell::new(state.events.clone());
    let claims = Cell::new(0);
    let releases = Cell::new(0);
    let asks = Cell::new(0);
    let passes = Cell::new(0_usize);
    let delayed = rig.path("home/delay-clone");
    let unblock = rig.path("home/finish-clone");
    let (observed, setup_passes) = mpsc::channel();
    let logs = rig.path("logs/build");
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let pass = passes.get() + 1;
            passes.set(pass);
            let third_in_flight = claims.get() == 3 && !unblock.exists();
            if third_in_flight || (claims.get() == 4 && !unblock.exists()) {
                // Make both the third failure and the successful retry visible at
                // demand. The worker's ask can arrive several passes after setup.
                let launches = starts.borrow();
                let launch = launches.last().unwrap()["launch"].as_str().unwrap();
                observed.send(pass).unwrap();
                fs::write(&unblock, "").unwrap();
                until(|| {
                    logs.join(format!("{launch}.setup.json"))
                        .exists()
                        .then_some(())
                });
            }
            let cards = if third_in_flight
                || (releases.get() < 4 && releases.get() + asks.get() + 1 == starts.borrow().len())
            {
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
            record_start(&starts, req, seconds());
        }
        if events_read(req) {
            return event_page(&starts);
        }
        if req.path.ends_with("/claims") {
            let sequence = claims.get() + 1;
            claims.set(sequence);
            if sequence == 3 {
                fs::write(&delayed, "").unwrap();
            }
            if sequence == 4 {
                fs::remove_file(&unblock).unwrap();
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
    let cmd = rig.git_wrapper(
        &api,
        r#"
case "$*" in
    *mapped.git*)
        i=0
        while [ -f "$HOME/delay-clone" ] && [ ! -f "$HOME/finish-clone" ] && [ "$i" -lt 1000 ]; do
            sleep 0.01
            i=$((i+1))
        done ;;
esac
"#,
    );
    let runner = rig.run_with(cmd, "1");
    calls(&api, "/release", 4);
    calls(&api, "/asks", 1);
    // The next pass observes the new failure after the successful setup.
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 1);
    let out = runner.stop();
    let stderr = text(&out).1;
    let holds = run_lines(&stderr)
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
    let race = setup_passes.try_recv().unwrap();
    let recovered = setup_passes.try_recv().unwrap();
    assert!(
        start_passes[3] > race,
        "{start_passes:?}, third failure in pass {race}"
    );
    // The successful fourth launch ends the streak even though a later launch fails again.
    assert_eq!(holds.len(), recovered - race, "{stderr}");
}

#[test]
fn expired_pre_claim_failures_count_for_once_but_allow_a_loop_retry() {
    let rig = Rig::new();
    let origin = rig.path("origin.git");
    let unavailable = rig.path("unavailable.git");
    let state = rig.basic(Vec::new());
    fs::rename(&origin, &unavailable).unwrap();
    let card = repositories::filed(&rig, "card-1", "o/r");
    let starts = RefCell::new(state.events.clone());
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            record_start(&starts, req, seconds());
        }
        if req.path == DEMAND {
            return (
                200,
                json!({"lanes": [
                    lane("build", &["card-1"], 1, starts.borrow().len() as u32 - 1),
                ]})
                .to_string(),
            );
        }
        if events_read(req) {
            return event_page(&starts);
        }
        // Each worker clones for the base the API asks for, and can't.
        if req.path.ends_with("/claims") {
            assert!(req.json().get("base").is_none());
            return (409, problem("no_base", "a work card needs a base"));
        }
        if req.path == "/v1/epochs/demo/cards/card-1" {
            return (200, card.clone());
        }
        if req.path.ends_with("/queue") {
            return (200, queue("build", &["card-1"]));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    for start in 1..=6 {
        eprintln!("waiting for build start {start} of 6");
        calls(&api, "/starts", start);
    }
    runner.stop();
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 6);
    // The last worker outlives the loop, and its origin comes back below.
    let last = starts[5].json()["launch"].as_str().unwrap().to_owned();
    eprintln!("waiting for the sixth worker's setup record");
    until(|| {
        rig.path(&format!("logs/build/{last}.setup.json"))
            .exists()
            .then_some(())
    });
    assert!(requests(&api, "/release").is_empty());

    // The one-off count includes all six starts. In the loop their claim windows have
    // closed, and none had a claim to release or let lapse.
    // Neither a one-off pass nor a restarted loop may pause the lane for those failures.
    fs::rename(&unavailable, &origin).unwrap();
    let mut restarted = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    for (index, start) in starts.iter().enumerate() {
        let mut event = start_event(index as u64 + 2, "build", seconds() - 900);
        event["launch"] = start.json()["launch"].clone();
        restarted.events.push(event);
    }
    let pending_retry = retry_file(
        &rig,
        starts.last().unwrap().json()["launch"].as_str().unwrap(),
    );
    force_retry_at(
        &pending_retry,
        6,
        SystemTime::now() - Duration::from_secs(1),
    );
    let api = restarted.serve();
    let out = rig
        .cmd(&api)
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("build: start 0"), "{:?}", text(&out));
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 2);
    calls(&api, "/asks", 1);
    let out = runner.stop();
    assert!(
        text(&out).1.contains("setup failing (6 in a row)"),
        "{:?}",
        text(&out)
    );
    assert!(requests(&api, "/faults").is_empty());
    assert_eq!(requests(&api, "/starts").len(), 1);
}

#[test]
fn a_commit_its_origin_lacks_gives_the_claim_back_once_and_faults_the_lane() {
    let rig = Rig::new();
    repository(&rig.path("x"), &[("source", "in x\n")]);
    let elsewhere = repository(&rig.path("y"), &[("source", "in y\n")]);
    let judged = sh(&elsewhere, &["rev-parse", "HEAD"]);
    let origin = rig.path("x/origin.git");
    repositories::settings(&rig, &format!("\"a/x\" = {origin:?}"));
    let state = rig.basic(Vec::new());
    let events = RefCell::new(state.events.clone());
    let paused = Cell::new(false);
    let served = judged.clone();
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            return (
                200,
                json!({"lanes": [lane("build", &["review"], 1, 0)]}).to_string(),
            );
        }
        if req.path == BOARD && paused.get() {
            return (
                200,
                board(json!([{"lane":"build","paused":true}])).to_string(),
            );
        }
        if req.path.ends_with("/starts") {
            record_start(&events, req, seconds());
        }
        if events_read(req) {
            return event_page(&events);
        }
        if req.path.ends_with("/claims") {
            let target = repositories::target("review", "a/x");
            let claimed = repositories::reply("review", "review", Some(target), Some(&served));
            return (200, claimed.to_string());
        }
        if req.path.ends_with("/faults") {
            let mut events = events.borrow_mut();
            let seq = events.len() as u64 + 1;
            events.push(
                json!({"seq": seq, "at": seconds(), "actor": "run", "verb": "file",
                "event": {"verb": "file", "filing": {"kind": "fault", "lane": "build"},
                    "reason": req.json()["reason"]}, "opened": ["bug-fault"]}),
            );
            paused.set(true);
        }
        if req.path == "/v1/epochs/demo/cards/review" {
            return (
                200,
                repositories::reviews_result("review", "resume").to_string(),
            );
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/faults", 1);
    // Passes after the fault start nothing and file nothing more.
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 3);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{stderr}");
    assert_eq!(requests(&api, "/claims").len(), 1, "{stderr}");
    let released = requests(&api, "/release");
    assert_eq!(released.len(), 1, "{stderr}");
    assert_eq!(released[0].json()["setup"], true);
    let faults = requests(&api, "/faults");
    assert_eq!(faults.len(), 1, "{stderr}");
    assert!(faults[0].path.ends_with("/lanes/build/faults"));
    let reason = faults[0].json()["reason"].as_str().unwrap().to_owned();
    for named in [judged.as_str(), origin.to_str().unwrap()] {
        assert!(reason.contains(named), "{reason}");
    }
}

#[test]
fn a_fetch_cut_short_is_set_up_again_and_reviewed_without_a_fault() {
    let rig = Rig::new();
    let x = repository(&rig.path("x"), &[("source", "in x\n")]);
    // Origin holds the judged commit: it is origin's main.
    let judged = sh(&x, &["rev-parse", "HEAD"]);
    let origin = rig.path("x/origin.git");
    repositories::settings(&rig, &format!("\"a/x\" = {origin:?}"));
    tool(&rig.path("bin"), "harness", repositories::ACCEPT);
    let state = rig.basic(Vec::new());
    let events = RefCell::new(state.events.clone());
    let served = judged.clone();
    let claimable = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let cards: &[&str] = if claimable.get() { &["review"] } else { &[] };
            return (
                200,
                json!({"lanes": [lane("build", cards, 1, 0)]}).to_string(),
            );
        }
        if req.path.ends_with("/starts") {
            record_start(&events, req, seconds());
        }
        if events_read(req) {
            return event_page(&events);
        }
        if req.path.ends_with("/claims") {
            // A slow checkout can span another pass. Only a release offers the review again.
            claimable.set(false);
            let target = repositories::target("review", "a/x");
            let claimed = repositories::reply("review", "review", Some(target), Some(&served));
            return (200, claimed.to_string());
        }
        if req.path.ends_with("/claim-review/release") {
            claimable.set(true);
        }
        if req.path == "/v1/epochs/demo/cards/review" {
            return (
                200,
                repositories::reviews_result("review", "resume").to_string(),
            );
        }
        if req.path.ends_with("/claim-review/result") {
            let receipt = json!({"kind": "judged", "card": "review", "verdict": "accept"});
            return (
                200,
                json!({"repeated": false, "receipt": receipt, "opened": []}).to_string(),
            );
        }
        state.answer(req)
    });
    // The first fetch of the judged commit is cut short, as a dropped connection would be.
    let command = rig.git_wrapper(
        &api,
        &format!(
            r#"
case "$*" in
    *fetch*{judged}*)
        if [ ! -f "$HOME/cut-short" ]; then
            : > "$HOME/cut-short"
            echo "fatal: early EOF" >&2
            exit 128
        fi ;;
esac
"#
        ),
    );
    let runner = rig.run_with(command, "1");
    let results = calls(&api, "/claim-review/result", 1);
    let stderr = text(&runner.stop()).1;
    assert!(rig.path("home/cut-short").exists(), "{stderr}");
    assert_eq!(results[0].json()["verdict"], "accept", "{stderr}");
    let released = requests(&api, "/release");
    assert_eq!(released.len(), 1, "{stderr}");
    assert_eq!(released[0].json()["setup"], true);
    assert!(requests(&api, "/faults").is_empty(), "{stderr}");
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 2, "{stderr}");
    let clone = rig
        .path("trees.noindex/build")
        .join(claims[1].json()["launch"].as_str().unwrap());
    assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), judged);
    assert_eq!(
        fs::read_to_string(clone.join("packet-seen"))
            .unwrap()
            .trim(),
        "review"
    );
}

fn seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn record_start(starts: &RefCell<Vec<Value>>, request: &Request, at: u64) {
    let mut starts = starts.borrow_mut();
    let mut event = start_event(starts.len() as u64 + 1, "build", at);
    event["launch"] = request.json()["launch"].clone();
    starts.push(event);
}

#[test]
fn a_third_failure_during_client_setup_holds_the_unsent_start() {
    fail_first_worker(SecondStart::ReadingToken);
}

#[test]
fn a_third_setup_failure_stops_new_starts_in_the_same_batch() {
    fail_first_worker(SecondStart::AwaitingReply);
}

#[test]
fn an_unanswered_start_retries_after_the_third_setup_failure() {
    fail_first_worker(SecondStart::LostReply);
}

#[derive(Clone, Copy)]
enum SecondStart {
    ReadingToken,
    AwaitingReply,
    LostReply,
}

fn fail_first_worker(second: SecondStart) {
    let rig = Rig::new();
    let mut state = rig.basic(vec![lane("build", &["a", "b", "c"], 3, 0)]);
    seed_failures(&rig, &mut state.events, 2);
    let first_launch = rig.path("home/first-launch");
    let (pause_at, expected_sends) = match second {
        SecondStart::ReadingToken => (1, 1),
        SecondStart::AwaitingReply => (2, 2),
        SecondStart::LostReply => (2, 3),
    };
    let (release, held) = mpsc::channel();
    let sends = Cell::new(0);
    let first_claimed = Cell::new(false);
    let api = StandIn::start_with(move |req, _| {
        if req.path.ends_with("/starts") {
            // One request is answered at a time, so holding the second start's reply would hold
            // the first worker's claim too. Cut that start off until the claim is in.
            if pause_at == 2 && sends.get() == 1 && !first_claimed.get() {
                return Reply::Disconnect;
            }
            sends.set(sends.get() + 1);
            if sends.get() == 1 {
                fs::write(&first_launch, req.json()["launch"].as_str().unwrap()).unwrap();
            }
            if sends.get() == pause_at {
                held.recv_timeout(WAIT).unwrap();
                if matches!(second, SecondStart::LostReply) {
                    return Reply::Disconnect;
                }
            }
        }
        if req.path.ends_with("/claims") && req.json()["card"] != "a" {
            return (409, problem("nothing_claimable", "another worker took it")).into();
        }
        first_claimed.set(first_claimed.get() || req.path.ends_with("/claims"));
        state.answer(req).into()
    });
    let mut command = rig.git_wrapper(
        &api,
        r#"
case "$*" in
    *clone*/"$(cat "$HOME/first-launch")")
        i=0
        while [ ! -f "$HOME/fail-first" ] && [ "$i" -lt 1000 ]; do
            sleep 0.01
            i=$((i+1))
        done
        echo fixture-batch-setup-failure >&2
        exit 1 ;;
esac
"#,
    );
    command.env("CM_PATIENCE_SECONDS", "12");
    let runner = rig.run_with(command, "60");
    let starts = calls(&api, "/starts", pause_at);
    let launch = starts[0].json()["launch"].as_str().unwrap().to_owned();
    let fail = || {
        fs::write(rig.path("home/fail-first"), "").unwrap();
        let outcome = rig.path(&format!("logs/build/{launch}.setup.json"));
        until(|| outcome.exists().then_some(()));
    };
    match second {
        SecondStart::ReadingToken => gauges::during_client_setup(&rig, release, fail),
        SecondStart::AwaitingReply | SecondStart::LostReply => {
            fail();
            release.send(()).unwrap();
        }
    }
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    let starts = requests(&api, "/starts");
    assert!(starts.len() >= expected_sends, "{stderr}");
    let claims = calls(&api, "/claims", pause_at);
    assert_eq!(claims.len(), pause_at, "{stderr}");
    assert_eq!(claims[0].json()["card"], "a");
    assert_eq!(claims[0].json()["launch"], launch);
    if let Some(sent) = starts.get(1) {
        assert!(
            starts[2..].iter().all(|start| start.json() == sent.json()),
            "a retry changed the launch, or a third card started"
        );
        assert_eq!(claims[1].json()["card"], "b");
        assert_eq!(claims[1].json()["launch"], sent.json()["launch"]);
    }
    assert!(
        run_lines(&stderr).any(|line| {
            line.starts_with("cm run: hold: build: setup failing (3 in a row):")
                && line.contains("fixture-batch-setup-failure")
        }),
        "{stderr}"
    );
    let hold = logging::has(
        &stderr,
        &[
            " INFO ",
            r#"epoch="demo""#,
            "cm run: hold: build:",
            r#"lane="build""#,
            &format!(r#"launch="{launch}""#),
        ],
    );
    assert_eq!(hold.matches("launch=").count(), 1, "{hold}");
    assert!(
        !hold.contains("card=") && !hold.contains("account="),
        "{hold}"
    );
    assert!(requests(&api, "/faults").is_empty());
}

fn event_page(entries: &RefCell<Vec<Value>>) -> (u16, String) {
    (
        200,
        json!({"lineage":"l-1", "page":"all", "entries": *entries.borrow()}).to_string(),
    )
}

fn retry_file(rig: &Rig, launch: &str) -> PathBuf {
    rig.path(&format!("state/cm/demo/setup-retries/{launch}.json"))
}

fn force_retry_at(path: &Path, count: u32, at: SystemTime) {
    create(path.parent().unwrap());
    let retry = json!({"count":count, "at": at});
    fs::write(path, retry.to_string()).unwrap();
}

#[test]
fn a_restart_without_a_saved_deadline_retries_an_aged_failure_immediately() {
    let rig = Rig::new();
    let mut state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
    // The seventh failure was recorded more than ten minutes ago. The loop
    // exited before it could save the deadline, and the origin is still down.
    seed_failures(&rig, &mut state.events, 7);
    fs::rename(rig.path("origin.git"), rig.path("unavailable.git")).unwrap();
    let api = state.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let out = runner.stop();
    assert!(
        text(&out)
            .1
            .contains("setup failing (7 in a row): fixture failure 7")
    );
    assert_eq!(requests(&api, "/starts").len(), 1, "{:?}", text(&out));
}

#[test]
fn a_restart_keeps_the_deadline_and_observes_a_retry_worker_that_outlives_its_loop() {
    let rig = Rig::new();
    let unavailable = rig.path("unavailable.git");
    repositories::settings(&rig, &format!("\"a/x\" = {unavailable:?}"));
    let state = rig.basic(Vec::new());
    let mut events = state.events.clone();
    events[0]["at"] = json!(rig.now - 2 * 86400);
    seed_failures(&rig, &mut events, 3);
    let retry = retry_file(&rig, "old-4");
    force_retry_at(&retry, 3, SystemTime::now() + Duration::from_secs(300));

    let starts = RefCell::new(events);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            record_start(&starts, req, seconds());
        }
        if req.path == DEMAND {
            // Another claimable card and capacity are available even while the retry clones.
            return (
                200,
                json!({"lanes":[lane("build", &["bug", "waiting"], 2, 0)]}).to_string(),
            );
        }
        if events_read(req) {
            return event_page(&starts);
        }
        if req.path.ends_with("/claims") {
            let target = repositories::target("bug", "a/x");
            return (
                200,
                repositories::reply("bug", "bug", Some(target), None).to_string(),
            );
        }
        if req.path.ends_with("/release") {
            assert_eq!(req.json()["setup"], true);
        }
        state.answer(req)
    });

    let held = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let out = held.stop();
    assert!(requests(&api, "/starts").is_empty());
    assert!(requests(&api, "/stalls").is_empty());
    assert!(
        text(&out)
            .1
            .contains("setup failing (3 in a row): fixture failure 3")
    );

    force_retry_at(&retry, 3, SystemTime::now() - Duration::from_secs(1));
    let git = r#"
case "$*" in
    *unavailable.git*)
        touch "$HOME/clone-entered"
        i=0
        while [ ! -f "$HOME/finish-clone" ] && [ "$i" -lt 1000 ]; do
            sleep 0.02
            i=$((i+1))
        done ;;
esac
"#;
    let first = rig.run_with(rig.git_wrapper(&api, git), "60");
    until(|| rig.path("home/clone-entered").exists().then_some(()));
    calls(&api, "/health", 2);
    first.stop();
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert!(requests(&api, "/release").is_empty());

    let second = rig.run_with(rig.git_wrapper(&api, git), "1");
    calls(&api, "/health", 3);
    assert_eq!(
        requests(&api, "/starts").len(),
        1,
        "retry worker was still cloning"
    );
    fs::write(rig.path("home/finish-clone"), "").unwrap();
    calls(&api, "/release", 1);
    calls(&api, "/health", 4);
    let out = second.stop();
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert!(requests(&api, "/stalls").is_empty());
    assert!(
        text(&out)
            .1
            .contains("setup failing (3 in a row): fixture failure 3")
    );
    assert!(
        text(&out).1.contains("setup failing (4 in a row):"),
        "{:?}",
        text(&out)
    );
}

fn seed_failures(rig: &Rig, events: &mut Vec<Value>, count: u64) {
    let logs = rig.path("logs/build");
    create(&logs);
    for n in 1..=count {
        let seq = n + 1;
        events.push(start_event(seq, "build", seconds() - 7200 + n));
        let log = fs::File::create(logs.join(format!("old-{seq}.setup.json"))).unwrap();
        serde_json::to_writer(
            &log,
            &json!({
                "setup":"failed",
                "stage":"before_claim",
                "reason":format!("fixture failure {n}"),
            }),
        )
        .unwrap();
        let completed = UNIX_EPOCH + Duration::from_secs(seconds() - 7100 + n);
        log.set_times(fs::FileTimes::new().set_modified(completed))
            .unwrap();
    }
}

#[test]
fn a_successful_retry_allows_stalls_only_on_the_next_pass() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("other", "codex-exec", "model-a", "high"),
    ]);
    let mut state = rig.basic(vec![
        lane("Build", &["retry", "waiting"], 1, 1),
        lane("other", &["work"], 1, 0),
    ]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    seed_failures(&rig, &mut state.events, 3);
    state.events.push(start_event(5, "build", rig.now));
    force_retry_at(
        &retry_file(&rig, "old-4"),
        3,
        SystemTime::now() + Duration::from_secs(300),
    );
    let retry = rig.path("logs/build/old-5.setup.json");
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/other/starts") {
            // Build was already held, but the final refresh will see its success.
            fs::write(&retry, r#"{"setup":"ready"}"#).unwrap();
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    calls(&api, "/asks", 1);
    assert!(stderr.contains("setup failing (3 in a row)"), "{stderr}");
    let mut pass = 0;
    let mut stalls = Vec::new();
    for req in api.requests() {
        if req.path == DEMAND {
            pass += 1;
        } else if req.path.ends_with("/stalls") {
            stalls.push((pass, req.json()["card"].clone()));
        }
    }
    assert_eq!(stalls, [(2, json!("waiting"))], "{stderr}");
}

#[test]
fn a_known_pre_claim_failure_frees_the_hourly_slot() {
    let rig = Rig::new();
    rig.settings(&(default_harnesses() + &rig.lane_settings("build", "ceiling = 1")));
    let mut api = rig.basic(vec![lane("build", &["retry"], 1, 1)]);
    api.events.push(start_event(2, "build", rig.now - 30));
    create(&rig.path("logs/build"));
    fs::write(
        rig.path("logs/build/old-2.setup.json"),
        json!({"setup":"failed", "stage":"before_claim", "reason":"clone failed"}).to_string(),
    )
    .unwrap();
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{stderr}");
    calls(&api, "/asks", 1);
    assert_eq!(requests(&api, "/claims")[0].json()["card"], "retry");
}

fn empty_board() -> (u16, String) {
    let cost = json!({"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"unknown":0});
    (
        200,
        json!({
            "cards":[], "forces":0, "preflight_rejections":0,
            "lanes":[{"lane":"build","paused":false,"setup_releases":0}],
            "costs":{"work":cost,"gate":cost,"preflight":cost,"triage":cost,"waste":cost}
        })
        .to_string(),
    )
}

#[test]
fn setup_outcomes_reach_the_board_during_failed_demand_or_event_reads() {
    for (outage, cause) in [(EVENTS, "git clone"), (DEMAND, "fixture-worker-failure")] {
        let rig = Rig::new();
        let state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
        let mut history = state.events.clone();
        seed_failures(&rig, &mut history, 9);
        force_retry_at(
            &retry_file(&rig, "old-10"),
            9,
            SystemTime::now() - Duration::from_secs(1),
        );
        let unavailable = rig.path("unavailable.git");
        // Without the entry, the rig's GitHub has no a/x.
        if outage == DEMAND {
            repositories::settings(&rig, &format!("\"a/x\" = {unavailable:?}"));
        }
        let events = RefCell::new(history);
        let recovered = rig.path("home/recovered");
        let unblock = rig.path("home/fail-clone");
        let logs = rig.path("logs/build");
        let api = StandIn::start(move |req, _| {
            if req.path.split('?').next() == Some(outage)
                && events.borrow().len() > 10
                && !recovered.exists()
            {
                if outage == DEMAND {
                    let events = events.borrow();
                    let launch = events.last().unwrap()["launch"].as_str().unwrap();
                    fs::write(&unblock, "").unwrap();
                    let outcome = logs.join(format!("{launch}.setup.json"));
                    until(|| outcome.exists().then_some(()));
                }
                return (503, problem("no_path", "fixture read outage"));
            }
            if events_read(req) {
                return event_page(&events);
            }
            if req.path.ends_with("/starts") {
                record_start(&events, req, seconds());
            }
            if req.path.ends_with("/claims") {
                let target = repositories::target("bug", "a/x");
                return (
                    200,
                    repositories::reply("bug", "bug", Some(target), None).to_string(),
                );
            }
            if req.path == "/v1/epochs/demo/board?setup=true" {
                return empty_board();
            }
            state.answer(req)
        });
        let runner = rig.run_with(
            rig.git_wrapper(
                &api,
                r#"
case "$*" in
    *unavailable.git*)
        i=0
        while [ ! -f "$HOME/fail-clone" ] && [ "$i" -lt 1000 ]; do
            sleep 0.01
            i=$((i+1))
        done
        echo fixture-worker-failure >&2
        exit 1 ;;
esac
"#,
            ),
            "1",
        );
        // While the retry clones, the loop can still publish the ninth failure.
        until(|| {
            rig.status()["setup_holds"]["build"]
                .as_str()?
                .contains(cause)
                .then_some(())
        });
        let outage_passes = requests(&api, "/health").len() + 2;
        calls(&api, "/health", outage_passes);
        let out = rig.cmd(&api).arg("board").output().unwrap();
        assert!(out.status.success(), "{outage}: {:?}", text(&out));
        let board = String::from_utf8(out.stdout).unwrap();
        fs::write(rig.path("home/recovered"), "").unwrap();
        // A pass already in flight may have missed history. Wait for a fresh read
        // and the health request that follows its setup refresh.
        calls(&api, EVENTS, requests(&api, EVENTS).len() + 1);
        let recovered_pass = requests(&api, "/health").len() + 1;
        calls(&api, "/health", recovered_pass);
        let out = runner.stop();
        let stderr = text(&out).1;
        assert!(
            board.lines().any(|line| {
                line.starts_with("build: 10 consecutive worktree setup failures:")
                    && line.contains(cause)
            }),
            "{outage}: {board}\n{stderr}"
        );
        let holds: Vec<_> = run_lines(&stderr)
            .filter_map(|line| line.strip_prefix("cm run: hold: build: setup failing "))
            .collect();
        let nines = holds
            .iter()
            .take_while(|line| line.starts_with("(9 in a row): fixture failure 9"))
            .count();
        // One hold per pass, with ten failures twice during the outage and again after recovery.
        assert!(
            nines > 0 && nines + 2 <= outage_passes,
            "{outage}: {stderr}"
        );
        assert!(holds.len() >= recovered_pass, "{outage}: {stderr}");
        assert!(
            holds[nines..]
                .iter()
                .all(|line| line.starts_with("(10 in a row):") && line.contains(cause)),
            "{outage}: {stderr}"
        );
        assert_eq!(requests(&api, "/starts").len(), 1, "{outage}: {stderr}");
        assert!(requests(&api, "/faults").is_empty());
        if outage == DEMAND {
            let releases = calls(&api, "/release", 1);
            assert_eq!(releases[0].json()["setup"], true);
        }
    }
}

#[test]
fn ten_pre_claim_failures_leave_a_board_alert_and_the_lane_keeps_retrying() {
    // The clone is the one made after the API asks for a base.
    let clone = "could not prepare repository o/r from \"git@github.com:o/r.git\": git clone";
    for (site, cause) in [("clone", clone), ("fetch", "fixture-fetch-failure")] {
        let rig = Rig::new();
        let state = rig.basic(vec![lane("build", &["bug"], 1, 0)]);
        let mut history = state.events.clone();
        seed_failures(&rig, &mut history, 9);
        let pending = retry_file(&rig, "old-10");
        force_retry_at(&pending, 9, SystemTime::now() - Duration::from_secs(1));
        if site == "clone" {
            fs::rename(rig.path("origin.git"), rig.path("unavailable.git")).unwrap();
        }
        let bug = repositories::filed(&rig, "bug", "o/r");
        let events = RefCell::new(history);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                record_start(&events, req, seconds());
            }
            if req.path == DEMAND {
                let pending = (events.borrow().len() - 10) as u32;
                return (
                    200,
                    json!({"lanes":[lane("build", &["bug"], 1, pending)]}).to_string(),
                );
            }
            if events_read(req) {
                return event_page(&events);
            }
            if req.path.ends_with("/claims") {
                return (409, problem("no_base", "a work card needs a base"));
            }
            if req.path == "/v1/epochs/demo/cards/bug" {
                return (200, bug.clone());
            }
            if req.path == "/v1/epochs/demo/board?setup=true" {
                return empty_board();
            }
            state.answer(req)
        });
        let board = || {
            let out = rig.cmd(&api).arg("board").output().unwrap();
            assert!(out.status.success(), "{site}: {:?}", text(&out));
            String::from_utf8(out.stdout).unwrap()
        };
        let run = |every| {
            if site == "clone" {
                return rig.run(&api, every);
            }
            let git = r#"
case " $* " in
    *" fetch "*) echo fixture-fetch-failure >&2; exit 1 ;;
esac
"#;
            rig.run_with(rig.git_wrapper(&api, git), every)
        };
        let prefix = "build: 10 consecutive worktree setup failures:";
        assert!(!board().contains(prefix), "{site}");
        let runner = run("1");
        let seen = calls(&api, "/starts", 1);
        let body = seen[0].json();
        let launch = body["launch"].as_str().unwrap();
        let tenth = retry_file(&rig, launch);
        until(|| {
            rig.path(&format!("logs/build/{launch}.setup.json"))
                .exists()
                .then_some(())
        });
        // Wait for a pass that reads demand after the outcome was published.
        let next_pass = requests(&api, DEMAND).len() + 1;
        calls(&api, DEMAND, next_pass);
        calls(&api, "/health", next_pass);
        let out = runner.stop();
        let view = board();
        let alerts: Vec<_> = view
            .lines()
            .filter(|line| line.starts_with(prefix))
            .collect();
        assert_eq!(alerts.len(), 1, "{site}: {view}");
        assert!(alerts[0].contains(cause), "{site}: {}", alerts[0]);
        assert!(
            text(&out).1.contains("setup failing (10 in a row)"),
            "{site}: {:?}",
            text(&out)
        );
        // Elapse the saved backoff and retry. The same alert stays on the board.
        force_retry_at(&tenth, 10, SystemTime::now() - Duration::from_secs(1));
        let retry = run("60");
        let seen = calls(&api, "/starts", 2);
        let next = seen[1].json();
        let next = next["launch"].as_str().unwrap();
        until(|| {
            rig.path(&format!("logs/build/{next}.setup.json"))
                .exists()
                .then_some(())
        });
        let out = retry.stop();
        assert!(
            text(&out).1.contains("setup failing (10 in a row)"),
            "{site}: {:?}",
            text(&out)
        );
        assert_eq!(board(), view, "{site}");
        assert!(requests(&api, "/faults").is_empty(), "{site}");
        assert!(requests(&api, "/release").is_empty(), "{site}");
    }
}

#[test]
fn aged_setup_failure_does_not_erase_another_starts_pending_reservation() {
    let rig = Rig::new();
    let state = rig.basic(Vec::new());
    let mut events = state.events.clone();
    seed_failures(&rig, &mut events, 1);
    let events = RefCell::new(events);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let now = seconds();
            let mut events = events.borrow_mut();
            events[1]["at"] = json!(now - 600);
            events.push(start_event(3, "build", now - 30));
            return (
                200,
                json!({"lanes":[lane("build", &["card"], 1, 1)]}).to_string(),
            );
        }
        if events_read(req) {
            return event_page(&events);
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    runner.stop();
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn a_one_off_watchdog_uses_the_loops_setup_records() {
    let rig = Rig::new();
    let state = rig.basic(Vec::new());
    let mut events = state.events.clone();
    seed_failures(&rig, &mut events, 3);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            return (200, json!({"lanes":[lane("build", &[], 1, 0)]}).to_string());
        }
        if events_read(req) {
            return (
                200,
                json!({"lineage":"l-1","page":"all","entries":events}).to_string(),
            );
        }
        state.answer(req)
    });
    // The loop registers the configured log location before a one-off pass reads it.
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    runner.stop();
    let out = rig
        .cmd(&api)
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(requests(&api, "/faults").is_empty());
}

#[test]
fn concurrent_starts_claim_in_order_through_no_base_and_refill_one_slot() {
    let rig = Rig::new();
    repositories::settings(&rig, "");
    let one = repositories::filed(&rig, "one", "o/r");
    tool(
        &rig.path("bin"),
        "harness",
        &HARNESS.replace("$HOME/let-worker-finish", "let-worker-finish"),
    );
    fs::write(rig.path("home/hold-worker"), "").unwrap();
    let state = rig.basic(vec![]);
    let events = RefCell::new(state.events.clone());
    let cards = ["one", "two", "three"];
    let next = Cell::new(0);
    let finished = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let claimed = next.get();
            let room = 2 + finished.get() - claimed;
            let pending = events.borrow().len() - 1 - 2 * claimed;
            let row = lane("build", &cards[claimed..], room as u32, pending as u32);
            return (200, json!({"lanes":[row]}).to_string());
        }
        if events_read(req) {
            return event_page(&events);
        }
        if req.path.ends_with("/starts") {
            record_start(&events, req, seconds());
        }
        if req.path.ends_with("/queue") {
            return (200, queue("build", &cards[next.get()..]));
        }
        if req.path == "/v1/epochs/demo/cards/one" {
            return (200, one.clone());
        }
        if req.path.ends_with("/claims") {
            let body = req.json();
            let card = body["card"].as_str().unwrap();
            if cards.get(next.get()) != Some(&card) {
                return (
                    409,
                    problem("nothing_claimable", "only the head can be claimed"),
                );
            }
            if card == "one" && body.get("base").is_none() {
                return (409, problem("no_base", "need the client base"));
            }
            next.set(next.get() + 1);
            let seq = events.borrow().len() as u64 + 1;
            events.borrow_mut().push(claim_event(
                seq,
                "build",
                seconds(),
                &body["launch"],
                card,
                1,
            ));
            if card != "one" {
                let mut target = repositories::target(card, "o/r");
                target["base"] = json!({"from":"preflight", "commit":state.base});
                return (
                    200,
                    repositories::reply(card, "work", Some(target), None).to_string(),
                );
            }
        }
        if req.path.ends_with("/asks") {
            finished.set(finished.get() + 1);
        }
        state.answer(req)
    });
    // Hold the first retry across a pass. The second start must already be
    // counted, but its claim cannot overtake the first.
    let cmd = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" clone "*) gate=retry ;;
    *" checkout "*"card/demo/one "*) gate=checkout ;;
    *) gate= ;;
esac
if [ -n "$gate" ]; then
    i=0
    while [ ! -f "$HOME/$gate" ] && [ "$i" -lt 400 ]; do
        sleep .05
        i=$((i + 1))
    done
    test -f "$HOME/$gate" || exit 1
fi
"#,
    );
    let runner = rig.run_with(cmd, "1");
    calls(&api, "/claims", 1);
    calls(&api, "/health", requests(&api, DEMAND).len() + 1);
    let starts = requests(&api, "/starts");
    let before_retry = requests(&api, "/claims");
    fs::write(rig.path("home/retry"), "").unwrap();
    assert_eq!(starts.len(), 2);
    let first_pass = api
        .requests()
        .into_iter()
        .take_while(|r| r.path != "/health");
    assert_eq!(
        first_pass.filter(|r| r.path.ends_with("/starts")).count(),
        2
    );
    assert_eq!(before_retry.len(), 1);
    assert_eq!(before_retry[0].json()["card"], "one");
    // The first checkout must not hold up the second claim.
    calls(&api, "/claims", 3);
    fs::write(rig.path("home/checkout"), "").unwrap();
    let tree = |i: usize| {
        rig.path("trees.noindex/build")
            .join(starts[i].json()["launch"].as_str().unwrap())
    };
    until(|| {
        (0..2)
            .all(|i| tree(i).join("worker-ready").exists())
            .then_some(())
    });
    let pass = requests(&api, DEMAND).len();
    calls(&api, "/health", pass + 1);
    assert_eq!(requests(&api, "/starts").len(), 2);
    fs::remove_file(rig.path("home/hold-worker")).unwrap();
    fs::write(tree(0).join("let-worker-finish"), "").unwrap();
    calls(&api, "/claims", 4);
    assert!(requests(&api, "/asks")[0].path.ends_with("/claim-one/asks"));
    assert!(!tree(1).join(".cm/result.json").exists());
    fs::write(tree(1).join("let-worker-finish"), "").unwrap();
    calls(&api, "/asks", 3);
    runner.stop();
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 3);
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 4);
    for (request, (card, index)) in
        claims
            .iter()
            .zip([("one", 0), ("one", 0), ("two", 1), ("three", 2)])
    {
        assert_eq!(request.json()["card"], card);
        assert_eq!(request.json()["launch"], starts[index].json()["launch"]);
    }
}

#[test]
fn nothing_claimable_frees_the_card_and_budget_on_the_next_pass() {
    let rig = Rig::new();
    rig.settings(&(default_harnesses() + &rig.lane_settings("build", "ceiling = 1")));
    let state = rig.basic(vec![]);
    let events = RefCell::new(state.events.clone());
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let pending = events.borrow().len() as u32 - 1;
            let row = lane("build", &["one", "two"], 1, pending);
            return (200, json!({"lanes":[row]}).to_string());
        }
        if events_read(req) {
            return event_page(&events);
        }
        if req.path.ends_with("/starts") {
            record_start(&events, req, seconds());
        }
        if req.path.ends_with("/claims") && events.borrow().len() == 2 {
            return (409, problem("nothing_claimable", "no card yet"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    let first = calls(&api, "/claims", 1)[0].json();
    calls(&api, "/health", 1);
    runner.stop();
    let log = rig
        .path("logs/build")
        .join(format!("{}.log", first["launch"].as_str().unwrap()));
    fs::File::open(log).unwrap().lock().unwrap();

    // A fresh process must also recognize the empty exit from its local history.
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 2);
    runner.stop();
    assert_eq!(requests(&api, "/starts").len(), 2);
    calls(&api, "/asks", 1);
    let second = requests(&api, "/claims")[1].json();
    assert_eq!(second["card"], "one");
    assert_ne!(first["launch"], second["launch"]);
}

#[test]
fn three_blocked_reads_back_off_then_fix_spends_a_round() {
    reader_backoff(
        "could not open the code",
        r#"echo '{"verdict":"accept","findings":[],"blocked":"could not open the code"}' > .cm/result.json"#,
    );
}

#[test]
fn three_failed_starts_hold_the_review_until_a_command_exits() {
    reader_backoff(
        "codex-exec: no command ran: command failed to start",
        r#"
echo '{"type":"item.started","item":{"type":"command_execution","id":"one","exit_code":null}}'
printf '%s\n' '{"type":"item.completed","item":{"type":"command_execution","id":"one","status":"failed","exit_code":-1,"aggregated_output":"Failed to create unified exec process: No file descriptors available (os error 24): \"check --token private-marker\""}}'
echo '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
"#,
    );
}

fn reader_backoff(reason: &str, blocked: &str) {
    let rig = Rig::new();
    let state = rig.basic(Vec::new());
    let entries = RefCell::new(state.events.clone());
    let ready = Cell::new(true);
    let releases = Cell::new(0);
    let attempts = Cell::new(2);
    let fix = rig.path("home/fix");
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat >/dev/null
echo '{"usage":{"input_tokens":10,"cached_input_tokens":4,"output_tokens":2}}'
if [ -f "$HOME/fix" ]; then
    echo '{"type":"item.completed","item":{"type":"command_execution","id":"two","status":"failed","exit_code":1}}'
    echo '{"verdict":"fix","findings":[{"row":"checks","text":"missing test"}],"blocked":null}' > .cm/result.json
else
    BLOCKED
fi
"#.replace("BLOCKED", blocked).as_str(),
    );
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let cards: &[&str] = if ready.get() { &["read"] } else { &[] };
            return (
                200,
                json!({"lanes":[lane("build", cards, 1, 0)]}).to_string(),
            );
        }
        if events_read(req) {
            return event_page(&entries);
        }
        if req.path.ends_with("/starts") {
            ready.set(false);
            record_start(&entries, req, seconds());
        }
        if req.path.ends_with("/claims") {
            assert!(attempts.get() < 3, "attempt cap reached");
            let mut reply = claimed(req, &state.base);
            reply["card_kind"] = json!("review");
            reply["judges"] = json!({"kind":"commit", "commit":state.base});
            if releases.get() == 3 {
                fs::write(&fix, "").unwrap();
            }
            return (200, reply.to_string());
        }
        if req.path == "/v1/epochs/demo/cards/read" {
            let read = json!({"kind":"commit", "commit":state.base});
            return (200, repositories::review_view("read", read).to_string());
        }
        if req.path.ends_with("/release") {
            if req.json()["setup"] != true {
                attempts.set(attempts.get() + 1);
            }
            releases.set(releases.get() + 1);
            ready.set(true);
        }
        if req.path.ends_with("/result") {
            let receipt = json!({"kind":"judged", "card":"read", "verdict":"fix"});
            return (
                200,
                json!({"repeated":false, "receipt":receipt, "opened":[]}).to_string(),
            );
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    let releases = calls(&api, "/release", 3);
    for req in releases {
        assert_eq!(req.json()["setup"], true);
        assert_eq!(
            req.json()["reason"],
            format!("the reader could not check the subject: {reason}")
        );
        assert_eq!(
            req.json()["usage"],
            json!({"input_tokens":10,"cached_input_tokens":4,"output_tokens":2})
        );
    }
    until(|| (rig.status()["setup_holds"]["build"] == reason).then_some(()));
    let results = calls(&api, "/result", 1);
    until(|| rig.status()["setup_holds"]["build"].is_null().then_some(()));
    let log = text(&runner.stop()).1;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].json()["verdict"], "fix");
    assert_eq!(requests(&api, "/starts").len(), 4);
    assert!(
        log.contains(&format!("setup failing (3 in a row): {reason}")),
        "{log}"
    );
    let third = &requests(&api, "/starts")[2].json();
    let retry = retry_file(&rig, third["launch"].as_str().unwrap());
    let saved: Value = serde_json::from_slice(&fs::read(retry).unwrap()).unwrap();
    assert_eq!(saved["count"], 3);
    let deadline: SystemTime = serde_json::from_value(saved["at"].clone()).unwrap();
    assert!(SystemTime::now() >= deadline);
}
