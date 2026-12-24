//! What a lane needs in the settings: nothing, unless it differs.

use super::*;

/// `[run]`'s login is every Claude lane's, and a lane's own is that lane's alone.
#[test]
fn a_lanes_own_profiles_win_for_that_lane_alone() {
    let rig = Rig::new();
    let kit = |lane| (lane, "claude-print", "claude-model-a", "high");
    rig.configure(&["build", "other"].map(kit));
    for name in ["shared", "own"] {
        create(&rig.path(&format!("home/.claude-{name}")));
    }
    rig.settings(&format!(
        "[run]\nprofiles = ['shared']\n{}[lanes.other]\nprofiles = ['own']\n",
        default_harnesses()
    ));
    let lanes = [
        lane("build", &["card-1"], 1, 0),
        lane("other", &["card-2"], 1, 0),
    ];
    let api = rig.basic(lanes.to_vec()).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 2);
    runner.stop();
    for (lane, card, profile) in [("build", "card-1", "shared"), ("other", "card-2", "own")] {
        let claim = &requests(&api, &format!("/{lane}/claims"))[0];
        let profile = rig.path(&format!("home/.claude-{profile}"));
        rig.assert_worker(
            claim,
            lane,
            card,
            "claude-model-a high",
            profile.to_str().unwrap(),
        );
    }
}

/// The lane is paused while its worker runs. The worker finishes, the lane's next card waits
/// with one sentence that calls nothing wrong, and the lane beside it starts.
#[test]
fn a_paused_lane_starts_nothing_while_its_worker_finishes_and_the_others_start() {
    let rig = Rig::new();
    rig.configure(&["build", "other"].map(|lane| (lane, "codex-exec", "model-a", "high")));
    rig.settings(&default_harnesses());
    fs::write(rig.path("home/hold-worker"), "").unwrap();
    let build = lane("build", &["card-1", "card-2"], 1, 0);
    let before = rig.basic(vec![build.clone()]);
    let after = rig.basic(vec![build, lane("other", &["card-3"], 1, 0)]);
    let paused = rig.path("home/paused");
    // Nothing is on offer from the first start until a pass has read the pause.
    let (between, started) = (rig.basic(vec![]), Cell::new(false));
    let api = StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        started.set(started.get() || path.ends_with("/build/starts"));
        match paused.exists() {
            true => after.answer(req),
            false if path == DEMAND && started.get() => between.answer(req),
            false => before.answer(req),
        }
    });
    let runner = rig.run(&api, "1");
    let claim = calls(&api, "/build/claims", 1)[0].json();
    let launch = claim["launch"].as_str().unwrap();
    let ready = rig.path(&format!("trees.noindex/build/{launch}/worker-ready"));
    until(|| ready.exists().then_some(()));
    rig.settings(&(default_harnesses() + "[lanes.build]\nceiling = 0\n"));
    // The pass now running may have read the settings before.
    calls(&api, "/health", requests(&api, "/health").len() + 2);
    fs::write(rig.path("home/paused"), "").unwrap();
    calls(&api, "/other/claims", 1);
    let passes = requests(&api, "/health").len();
    calls(&api, "/health", passes + 2);
    assert!(requests(&api, "/asks").is_empty(), "a worker was ended");
    fs::write(rig.path("home/let-worker-finish"), "").unwrap();
    calls(&api, "/asks", 2);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/build/starts").len(), 1, "{log}");
    let held: Vec<_> = run_lines(&log)
        .filter(|line| line.contains("build held"))
        .collect();
    assert_eq!(held.len(), 1, "{log}");
    let said = "cm run: build held (paused by the settings: ceiling = 0 under [lanes.build])";
    assert!(held[0].starts_with(said), "{log}");
}

/// With no login anywhere, a Claude lane holds and says what to set.
#[test]
fn a_claude_lane_with_no_login_says_where_to_name_one() {
    let rig = Rig::new();
    rig.configure(&[("build", "claude-print", "claude-model-a", "high")]);
    rig.settings(&default_harnesses());
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    let said =
        "build held (fault: no Claude profile in settings: list one in profiles under [run])";
    assert!(log.contains(said), "{log}");
    assert!(requests(&api, "/starts").is_empty(), "{log}");
}

/// A loop that ran on settings which named each folder left its state under the folders' full
/// paths. One started on settings with no lanes at all, by a relative path, finds the worker
/// still running, the setup that failed and the start that counts for the hour.
#[test]
fn a_loop_restarted_on_shorter_settings_finds_what_the_last_one_left() {
    let rig = Rig::new();
    let logs = rig.path("logs/build");
    create(&logs);
    let known = rig.path("state/cm/demo/setup-logs/build");
    create(&known);
    let logs_name = sha256(logs.to_str().unwrap());
    std::os::unix::fs::symlink(&logs, known.join(logs_name)).unwrap();
    rig.settings(&format!("[run]\nceiling = 3\n{}", default_harnesses()));
    let mut service = rig.basic(vec![lane("build", &["next", "later"], 5, 0)]);
    cleanup::open_claim(&rig, &mut service, "build", "running");
    cleanup::open_claim(&rig, &mut service, "build", "dead");
    // It failed before its claim, so it takes none of the hour's three. The other two do.
    service.events.push(start_event(6, "build", rig.now - 30));
    let failed = json!({"setup": "failed", "stage": "before_claim", "reason": "clone failed"});
    fs::write(logs.join("old-6.setup.json"), failed.to_string()).unwrap();
    fs::write(logs.join("running.setup.json"), r#"{"setup":"ready"}"#).unwrap();
    let running = fs::File::open(logs.join("running.log")).unwrap();
    running.try_lock().unwrap();
    let api = StandIn::start(move |req, _| {
        let Some(name) = req.path.strip_prefix("/v1/epochs/demo/cards/") else {
            return service.answer(req);
        };
        let mut view = expired_view(&json!(name), ended::FAR);
        view["line"]["card"] = json!(name);
        view["detail"]["standing"]["claim"] = json!(format!("claim-{name}"));
        view["detail"]["standing"]["generation"] = json!(1);
        (200, view.to_string())
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    let released: Vec<_> = requests(&api, "/release")
        .into_iter()
        .map(|r| r.path)
        .collect();
    assert_eq!(
        released,
        ["/v1/epochs/demo/claims/claim-dead/release"],
        "{log}"
    );
    assert_eq!(requests(&api, "/build/starts").len(), 1, "{log}");
    assert!(
        log.contains("build held (hourly ceiling 3 for wasted starts"),
        "{log}"
    );
}

/// `cm run --loop --key <file>` alone: the lane table and the settings are the ones the user's
/// config names, for the start, its check and its traces.
#[test]
fn a_loop_takes_its_lane_table_and_settings_from_the_users_config() {
    let rig = Rig::new();
    rig.settings(
        &(default_harnesses()
            + "[telemetry]\ntraces_endpoint = 'http://127.0.0.1:9'\nheaders_file = 'none'\n"),
    );
    let config = rig.path("home/.config/cm");
    create(&config);
    let (lanes, settings) = (rig.path(LANES), rig.path("settings.toml"));
    let text_of = format!("epoch = 'demo'\nlanes = {lanes:?}\nsettings = {settings:?}\n");
    fs::write(config.join("config.toml"), text_of).unwrap();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let start = |extra: &[&str]| {
        let mut command = rig.without_epoch(&api, Path::new(env!("CARGO_BIN_EXE_cm")));
        command.env_remove("XDG_CONFIG_HOME");
        command.args(["run", "--loop"]).args(extra);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command.process_group(0);
        Runner(Some(command.spawn().unwrap()))
    };
    let key = ["--key", rig.key.to_str().unwrap()];
    // Its settings' [telemetry] is read before anything starts.
    let refused = start(&key).output();
    assert!(!refused.status.success() && text(&refused).1.contains("[telemetry]"));
    rig.settings(&default_harnesses());
    start(&[&key[..], &["--check"]].concat()).finish();
    let keyless = start(&[]).output();
    assert!(text(&keyless).1.contains("--key"), "{:?}", text(&keyless));
    assert!(api.requests().is_empty());

    let runner = start(&key);
    calls(&api, "/asks", 1);
    runner.stop();
    let claim = &requests(&api, "/claims")[0];
    rig.assert_worker(claim, "build", "card-1", "model-a high", "none");
}
