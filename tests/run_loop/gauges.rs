use super::*;
use time::OffsetDateTime;

const WEEK: u64 = 7 * 86_400;
const CODEX_ARGS: &str = "usage --provider codex --json | none";

impl Rig {
    fn profiles(&self, profiles: &[(&str, &str)]) {
        let mut lanes = vec![("build", "codex-exec", "model-a", "high")];
        lanes.extend(
            profiles
                .iter()
                .map(|&(lane, _)| (lane, "claude-print", "model-b", "low")),
        );
        self.configure(&lanes);
        let mut settings = default_harnesses();
        settings.push_str(&self.lane_settings("build", ""));
        for &(lane, profile) in profiles {
            create(&self.path(&format!("home/.claude-{profile}")));
            settings.push_str(&self.lane_settings(lane, &format!("profile = {profile:?}")));
        }
        self.settings(&settings);
    }

    fn gauge(&self, account: &str, used: f64, reset: Option<&str>) {
        let mut weekly = json!({ "usedPercent": used, "windowMinutes": 10080 });
        if let Some(reset) = reset {
            weekly["resetsAt"] = json!(reset);
        }
        self.weekly_gauge(account, weekly);
    }

    fn push_through_written_at(&self, entries: &str, edit: Duration) {
        self.settings(&format!("push_through = [{entries}]\n{}", settings(self)));
        fs::File::open(self.path("settings.toml"))
            .unwrap()
            .set_modified(UNIX_EPOCH + edit)
            .unwrap();
    }

    fn weekly_gauge(&self, account: &str, weekly: Value) {
        // The primary window and a second provider element are decoys.
        let stdout = json!([
            { "usage": { "primary": {"usedPercent": 100}, "secondary": weekly } },
            { "usage": { "secondary": {"usedPercent": 100} } }
        ]);
        fs::write(
            self.path(&format!("home/gauge-{account}.json")),
            stdout.to_string(),
        )
        .unwrap();
    }

    fn gauge_calls(&self) -> Vec<String> {
        match fs::read_to_string(self.path("home/gauge-calls")) {
            Ok(text) => text.lines().map(str::to_owned).collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("{error}"),
        }
    }

    fn claude_args(&self, profile: &str) -> String {
        format!(
            "usage --provider claude --source cli --json | {}",
            self.path(&format!("home/.claude-{profile}")).display()
        )
    }
}

fn wall_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn stamp(seconds: u64) -> String {
    let date = OffsetDateTime::from_unix_timestamp(seconds.try_into().unwrap()).unwrap();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second(),
    )
}

fn settings(rig: &Rig) -> String {
    fs::read_to_string(rig.path("settings.toml")).unwrap()
}

fn entry(account: &str, until: &str) -> String {
    format!("push_through = [{{ account = {account:?}, until = {until:?} }}]\n")
}

fn start_lanes(api: &StandIn) -> Vec<String> {
    requests(api, "/starts")
        .iter()
        .map(|req| req.path.split('/').nth(5).unwrap().to_owned())
        .collect()
}

fn hold_lines(stderr: &str, account: &str) -> Vec<String> {
    let prefix = format!("cm run: {account} held ");
    stderr
        .lines()
        .filter(|line| line.starts_with(&prefix))
        .map(str::to_owned)
        .collect()
}

fn two_passes_with_demand(api: Api, before_answer: impl Fn(&Request) + Send + 'static) -> StandIn {
    // A slow worker or test thread may let the loop reach another pass before stop().
    let demands = Cell::new(0);
    StandIn::start(move |req, _| {
        if req.path == DEMAND {
            demands.set(demands.get() + 1);
            if demands.get() > 2 {
                return (200, json!({"lanes": []}).to_string());
            }
        }
        before_answer(req);
        api.answer(req)
    })
}

#[test]
fn weekly_ceilings_are_per_account_and_gauges_read_before_any_start() {
    for (codex, shared, expected, held, ceiling, held_lanes) in [
        (
            94.0,
            90.0,
            &["build", "other"][..],
            "claude:shared",
            90,
            "review, test",
        ),
        (
            95.0,
            89.0,
            &["review", "other", "test"][..],
            "codex",
            95,
            "build",
        ),
    ] {
        let rig = Rig::new();
        rig.profiles(&[
            ("review", "shared"),
            ("other", "separate"),
            ("test", "shared"),
            ("idle", "idle"),
        ]);
        let reset = stamp(wall_seconds() + 7200);
        rig.gauge("codex", codex, Some(&reset));
        rig.gauge("claude:shared", shared, Some(&reset));
        let api = rig.basic(vec![
            lane("build", &["card-1"], 1, 0),
            lane("review", &["card-2"], 1, 0),
            lane("other", &["card-3"], 1, 0),
            lane("test", &["card-4"], 1, 0),
            lane("idle", &["no-room"], 0, 0),
        ]);
        let args = rig.path("home/gauge-calls");
        let before_start = RefCell::new(None);
        let (observed, probe) = mpsc::channel();
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") && before_start.borrow().is_none() {
                let log = fs::read_to_string(&args).unwrap_or_default();
                observed.send(log.clone()).unwrap();
                before_start.replace(Some(log));
            }
            api.answer(req)
        });
        let mut command = rig.cmd(&api);
        command.env("CLAUDE_CONFIG_DIR", rig.path("home/.claude-inherited"));
        let runner = rig.run_with(command, "60");
        let expected_args = [
            CODEX_ARGS.to_owned(),
            rig.claude_args("shared"),
            rig.claude_args("separate"),
        ];
        let before_first = probe.recv_timeout(WAIT).unwrap();
        assert_eq!(before_first.lines().collect::<Vec<_>>(), expected_args);
        calls(&api, "/health", 1);
        calls(&api, "/asks", expected.len());
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api), expected);
        assert_eq!(rig.gauge_calls(), expected_args);
        let lines = hold_lines(&stderr, held);
        assert_eq!(lines.len(), 1, "{stderr}");
        for detail in [
            format!("{ceiling}% weekly"),
            format!("ceiling {ceiling}%"),
            reset,
            format!("lanes {held_lanes}"),
        ] {
            assert!(lines[0].contains(&detail), "{detail}: {stderr}");
        }
    }
}

#[test]
fn codex_and_claude_profile_named_codex_have_independent_push_throughs() {
    for (pushed, held, lane, profile) in [
        ("codex", "claude:codex", "build", "none"),
        ("claude:codex", "codex", "review", "codex"),
    ] {
        let rig = Rig::new();
        rig.profiles(&[("review", "codex")]);
        let reset = stamp(wall_seconds() + 7200);
        rig.gauge("codex", 99.0, Some(&reset));
        rig.gauge("claude:codex", 99.0, Some(&reset));
        rig.settings(&(entry(pushed, &reset) + &settings(&rig)));
        let api = rig
            .basic(vec![lane_demand("build", 2), lane_demand("review", 2)])
            .serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        calls(&api, "/asks", 2);
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api), [lane, lane]);
        assert_eq!(
            rig.gauge_calls(),
            [CODEX_ARGS.to_owned(), rig.claude_args("codex")]
        );
        assert_eq!(
            stderr
                .matches(&format!("cm run: {pushed} pushed through"))
                .count(),
            1,
            "{stderr}"
        );
        assert_eq!(hold_lines(&stderr, held).len(), 1, "{stderr}");
        assert!(hold_lines(&stderr, pushed).is_empty(), "{stderr}");
        let profile_dir = if profile == "none" {
            profile.to_owned()
        } else {
            rig.path("home/.claude-codex").display().to_string()
        };
        for req in requests(&api, "/claims") {
            let kit = if lane == "build" {
                "model-a high"
            } else {
                "model-b low"
            };
            let body = req.json();
            rig.assert_worker(
                &req,
                lane,
                body["card"].as_str().unwrap(),
                kit,
                &profile_dir,
            );
        }
    }
}

fn lane_demand(name: &str, count: u32) -> Value {
    let cards: Vec<_> = (1..=count).map(|n| format!("{name}-{n}")).collect();
    lane(
        name,
        &cards.iter().map(String::as_str).collect::<Vec<_>>(),
        count,
        0,
    )
}

#[test]
fn claude_without_a_reset_starts_until_its_configured_end() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let base = settings(&rig);
    let now = wall_seconds();
    for (until, reset, used, starts) in [
        (stamp(now + 86_400), None, 99.0, true),
        (stamp(now + 86_400), Some("not a reset time"), 99.0, true),
        (stamp(now - 1), None, 99.0, false),
        (stamp(now - 1), None, 89.0, true),
    ] {
        rig.gauge("claude:example", used, reset);
        rig.settings(&(entry("claude:example", &until) + &base));
        let api = rig.basic(vec![lane_demand("review", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        if starts {
            calls(&api, "/asks", 1);
        }
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api).len(), usize::from(starts), "{stderr}");
        assert_eq!(
            stderr.contains("claude:example pushed through"),
            used == 99.0 && starts,
            "{stderr}"
        );
        if used == 89.0 || !starts {
            assert!(
                stderr.contains(&format!("push_through ended at the configured end {until}")),
                "{stderr}"
            );
        }
        if reset.is_some() {
            assert!(stderr.contains("invalid resetsAt"), "{stderr}");
        }
    }
}

#[test]
fn malformed_entries_hold_only_known_accounts_and_explain_every_fault_each_pass() {
    for (entries, holds_build, details) in [
        (
            r#""codex", { until = true }, { account = 4 }"#,
            false,
            &[
                "entry 1: expected a table",
                "entry 2: account is required",
                "entry 3: account is required",
            ][..],
        ),
        (
            r#"{ account = "codex", until = 7 }"#,
            true,
            &[
                r#"entry 1 ("codex")"#,
                "until must be an RFC 3339 time string",
            ],
        ),
        (
            r#"{ account = "codex", until = "not a time", extra = true, other = false }"#,
            true,
            &[
                r#"entry 1 ("codex")"#,
                r#"unknown key "extra""#,
                r#"unknown key "other""#,
                r#"until "not a time" must be an RFC 3339 time"#,
            ],
        ),
        (
            r#"{ account = "codex" }, { account = "codex", until = "also wrong" }"#,
            true,
            &[
                r#"entry 2 ("codex")"#,
                "named twice",
                r#"until "also wrong" must be an RFC 3339 time"#,
            ],
        ),
        (
            r#"{ account = "claude:unknown", extra = true }"#,
            false,
            &[
                r#"entry 1 ("claude:unknown")"#,
                "no lane in the lane table",
                r#"unknown key "extra""#,
            ],
        ),
    ] {
        let rig = Rig::new();
        rig.profiles(&[("review", "example"), ("other", "unlisted")]);
        rig.gauge("codex", 0.0, None);
        rig.gauge("claude:example", 99.0, None);
        rig.settings(&format!(
            "push_through = [{entries}, {{ account = \"claude:example\" }}]\n{}",
            settings(&rig)
        ));
        let (release, held) = mpsc::channel();
        let health_checks = Cell::new(0);
        let api = two_passes_with_demand(
            rig.basic(vec![
                lane_demand("build", 1),
                lane_demand("review", 1),
                lane_demand("other", 1),
            ]),
            move |req| {
                if req.path == "/health" {
                    health_checks.set(health_checks.get() + 1);
                    if health_checks.get() == 2 {
                        held.recv_timeout(WAIT).unwrap();
                    }
                }
            },
        );
        let runner = rig.run(&api, "1");
        calls(&api, "/health", 2);
        let expected = if holds_build {
            &["review", "other"][..]
        } else {
            &["build", "review", "other"][..]
        };
        runner.interrupt();
        release.send(()).unwrap();
        let stderr = text(&runner.finish()).1;
        calls(&api, "/asks", expected.len());
        for detail in details {
            assert_eq!(stderr.matches(detail).count(), 2, "{detail}: {stderr}");
        }
        assert_eq!(
            stderr.matches("Starts held for this account").count(),
            if holds_build { 2 } else { 0 },
            "{stderr}"
        );
        assert_eq!(start_lanes(&api), expected);
    }
}

#[test]
fn rejected_entries_keep_the_reasons_lanes_have_no_account() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("reserved", "claude-print", "model-b", "high"),
        ("unconfigured", "claude-print", "model-b", "high"),
        ("unsupported", "claude-cli", "model-b", "high"),
    ]);
    let until = stamp(wall_seconds() + 7200);
    rig.settings(
        &(entry("claude:memory", &until)
            + &default_harnesses()
            + &rig.lane_settings("build", "")
            + &rig.lane_settings("reserved", r#"profile = "memory""#)),
    );
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    for detail in [
        r#"push_through entry 1 ("claude:memory"): no lane in the lane table has this account"#,
        r#"reserved: refused Claude profile "memory""#,
        "unconfigured: no Claude profile in settings",
        "unsupported: unsupported harness claude-cli",
    ] {
        assert!(stderr.contains(detail), "{detail}: {stderr}");
    }
    assert_eq!(start_lanes(&api), ["build"]);
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS]);
}

#[test]
fn crossing_the_reset_during_a_start_holds_the_remaining_lanes_and_runs_other_duties() {
    crossing_boundary(false);
}

#[test]
fn crossing_until_during_a_start_allows_its_retry_but_holds_new_launches() {
    crossing_boundary(true);
}

#[test]
fn reset_passing_during_client_setup_holds_the_first_start() {
    crossing_boundary_during_client_setup(false);
}

#[test]
fn until_passing_during_client_setup_holds_the_first_start() {
    crossing_boundary_during_client_setup(true);
}

fn crossing_boundary_during_client_setup(until_first: bool) {
    use rustix::fs::{Mode, OFlags, open};
    use std::io::Write;

    let rig = Rig::new();
    let api = rig.basic(vec![lane_demand("build", 2)]);
    let (release, held) = mpsc::channel();
    let api = StandIn::start(move |req, _| {
        if req.path == EVENTS {
            held.recv_timeout(WAIT).unwrap();
        }
        api.answer(req)
    });
    let boundary = wall_seconds() + 5;
    let (entry_end, weekly_reset) = if until_first {
        (stamp(boundary), stamp(boundary + 1800))
    } else {
        (stamp(boundary + 1800), stamp(boundary))
    };
    rig.gauge("codex", 99.0, Some(&weekly_reset));
    rig.settings(&(entry("codex", &entry_end) + &settings(&rig)));
    let runner = rig.run(&api, "60");
    calls(&api, EVENTS, 1);

    // Demand has read the run token. Make the next read wait for the test to
    // supply the token, then restore the file before any later duty reads it.
    let token = rig.path("tokens/demo/run.jwt");
    let saved = token.with_extension("saved");
    fs::rename(&token, &saved).unwrap();
    assert!(
        Command::new("mkfifo")
            .arg(&token)
            .status()
            .unwrap()
            .success()
    );
    release.send(()).unwrap();
    let writer = until(
        || match open(&token, OFlags::WRONLY | OFlags::NONBLOCK, Mode::empty()) {
            Ok(writer) => Some(writer),
            Err(rustix::io::Errno::NXIO) => None,
            Err(error) => panic!("opening test FIFO: {error}"),
        },
    );
    assert!(
        wall_seconds() < boundary,
        "client setup must start before the boundary"
    );
    until_passes(boundary);
    let contents = fs::read(&saved).unwrap();
    fs::rename(saved, token).unwrap();
    fs::File::from(writer).write_all(&contents).unwrap();

    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert!(start_lanes(&api).is_empty(), "{stderr}");
    assert!(!rig.path("trees/build").exists());
    assert!(!stderr.contains("pushed through"), "{stderr}");
    let lines = hold_lines(&stderr, "codex");
    assert_eq!(lines.len(), 1, "{stderr}");
    let (reason, time) = if until_first {
        ("push_through ended at the configured end", &entry_end)
    } else {
        ("push_through ended at the weekly reset", &weekly_reset)
    };
    assert!(
        lines[0].contains(reason) && lines[0].contains(time),
        "{stderr}"
    );
}

fn crossing_boundary(until_first: bool) {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("second", "codex-exec", "model-a", "high"),
        ("review", "claude-print", "model-b", "low"),
    ]);
    create(&rig.path("home/.claude-example"));
    let base = default_harnesses()
        + &rig.lane_settings("build", "")
        + &rig.lane_settings("second", "")
        + &rig.lane_settings("review", r#"profile = "example""#);
    let mut api = rig.basic(vec![
        lane_demand("build", 2),
        lane_demand("second", 1),
        lane_demand("review", 1),
    ]);
    api.events[0]["at"] = json!(rig.now - 90_000);
    for seq in 2..5 {
        api.events.push(start_event(seq, "build", rig.now - 90_000));
    }
    api.copy_age = None;
    let (release, held) = mpsc::channel();
    let first_start = Cell::new(true);
    let demands = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            demands.set(demands.get() + 1);
            if demands.get() > 2 {
                return (200, json!({"lanes": []}).to_string());
            }
        }
        if req.path.ends_with("/starts") && first_start.replace(false) {
            held.recv_timeout(WAIT).unwrap();
            if until_first {
                return (503, problem("store", "retry the same start"));
            }
        }
        api.answer(req)
    });
    let boundary = wall_seconds() + 5;
    let (until, reset) = if until_first {
        (stamp(boundary), stamp(boundary + 1800))
    } else {
        (stamp(boundary + 1800), stamp(boundary))
    };
    rig.gauge("codex", 99.0, Some(&reset));
    rig.settings(&(entry("codex", &until) + &base));
    let mut command = rig.cmd(&api);
    command.env("CM_PATIENCE_SECONDS", "12");
    let runner = rig.run_with(command, "1");
    let first = calls(&api, "/starts", 1).remove(0);
    assert!(first.path.ends_with("/build/starts"));
    assert!(
        wall_seconds() < boundary,
        "the first start must precede the boundary"
    );
    assert!(!rig.path("trees/build").exists());
    until_passes(boundary);
    // This account was below its ceiling when the pass read it.
    rig.gauge("claude:example", 99.0, None);
    release.send(()).unwrap();

    calls(&api, "/v1/copies", 2);
    calls(&api, "/asks", 2);
    let stderr = text(&runner.stop()).1;
    let held = hold_lines(&stderr, "codex");
    assert_eq!(held.len(), 2, "{stderr}");
    let (reason, time) = if until_first {
        ("push_through ended at the configured end", &until)
    } else {
        ("push_through ended at the weekly reset", &reset)
    };
    for line in held {
        for detail in [reason, time, "lanes build, second"] {
            assert!(line.contains(detail), "{detail}: {line}");
        }
    }
    assert_eq!(
        stderr.matches("codex pushed through").count(),
        1,
        "{stderr}"
    );
    assert_eq!(
        rig.gauge_calls(),
        [
            CODEX_ARGS.to_owned(),
            rig.claude_args("example"),
            CODEX_ARGS.to_owned()
        ]
    );
    let starts = requests(&api, "/starts");
    if until_first {
        assert_eq!(start_lanes(&api), ["build", "build", "review"]);
        assert_eq!(
            starts[0].json(),
            starts[1].json(),
            "retry changed the launch"
        );
    } else {
        assert_eq!(start_lanes(&api), ["build", "review"]);
    }
    let claims = requests(&api, "/claims");
    let build = claims
        .iter()
        .find(|req| req.path.ends_with("/build/claims"))
        .unwrap();
    assert_eq!(build.json()["launch"], first.json()["launch"]);
    rig.assert_worker(build, "build", "build-1", "model-a high", "none");
    let paths: Vec<_> = api.requests().into_iter().map(|req| req.path).collect();
    let first_copy = paths.iter().position(|path| path == "/v1/copies").unwrap();
    for duty in ["/build/faults", "/second/stalls", "/review/starts"] {
        assert!(
            paths[..first_copy].iter().any(|path| path.ends_with(duty)),
            "{duty}: {paths:?}"
        );
    }
}

fn until_passes(boundary: u64) {
    until(|| (wall_seconds() >= boundary).then_some(()));
}

#[test]
fn plain_codex_entry_expires_at_its_first_reset_even_if_the_gauge_rolls_forward() {
    a_reset_still_ends_the_override_after_rollover(false);
}

#[test]
fn a_weekly_reset_without_usage_still_ends_the_override() {
    a_reset_still_ends_the_override_after_rollover(true);
}

fn a_reset_still_ends_the_override_after_rollover(missing_usage: bool) {
    let rig = Rig::new();
    let reset = wall_seconds() + 5;
    let reset_text = stamp(reset);
    let config = format!(
        "push_through = [{{ account = \"codex\" }}]\n{}",
        settings(&rig)
    );
    rig.settings(&config);
    if missing_usage {
        rig.weekly_gauge("codex", json!({ "resetsAt": reset_text }));
    } else {
        rig.gauge("codex", 99.0, Some(&reset_text));
    }
    let (release, held) = mpsc::channel();
    let api = two_passes_with_demand(
        rig.basic(vec![lane(
            "build",
            &["build-1", "build-2", "build-3"],
            2,
            0,
        )]),
        {
            let demands = Cell::new(0);
            move |req| {
                if req.path == DEMAND {
                    demands.set(demands.get() + 1);
                    if demands.get() == 2 {
                        held.recv_timeout(WAIT).unwrap();
                    }
                }
            }
        },
    );
    let runner = rig.run(&api, "1");
    calls(&api, "/starts", 2);
    assert!(wall_seconds() < reset);
    calls(&api, DEMAND, 2);
    until_passes(reset);
    let next_reset = stamp(reset + WEEK);
    rig.gauge("codex", 99.0, Some(&next_reset));
    release.send(()).unwrap();
    calls(&api, "/health", 2);
    calls(&api, "/asks", 2);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build", "build"]);
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS, CODEX_ARGS]);
    assert_eq!(
        stderr.matches("codex pushed through").count(),
        1,
        "{stderr}"
    );
    let held = hold_lines(&stderr, "codex");
    assert_eq!(held.len(), 1, "{stderr}");
    assert!(
        held[0].contains(&format!(
            "push_through ended at the weekly reset {reset_text}"
        )),
        "{stderr}"
    );
    assert!(held[0].contains(&next_reset), "{stderr}");
    if missing_usage {
        assert!(
            stderr.contains("no number at usage.secondary.usedPercent"),
            "{stderr}"
        );
    }
}

#[test]
fn restart_preserves_the_observed_reset_for_plain_and_dated_entries() {
    for dated in [false, true] {
        let rig = Rig::new();
        let base = settings(&rig);
        let reset = wall_seconds() + 5;
        let reset_text = stamp(reset);
        let line = if dated {
            entry("codex", &stamp(reset + 86_400))
        } else {
            "push_through = [{ account = \"codex\" }]\n".to_owned()
        };
        let config = line + &base;
        rig.settings(&config);
        rig.gauge("codex", 99.0, Some(&reset_text));
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let mut runner = rig.run(&api, "60");
        calls(&api, "/asks", 1);
        calls(&api, "/health", 1);
        let stderr = if dated {
            // The saved boundary also survives a runner killed without cleanup.
            runner.0.as_mut().unwrap().kill().unwrap();
            let out = runner.output();
            assert!(!out.status.success());
            text(&out).1
        } else {
            text(&runner.stop()).1
        };
        assert_eq!(start_lanes(&api), ["build"], "{stderr}");
        assert!(stderr.contains("codex pushed through"), "{stderr}");

        until_passes(reset);
        rig.settings(&format!("# Unrelated comment\n{config}"));
        let next = stamp(reset + WEEK);
        rig.gauge("codex", 99.0, (!dated).then_some(&next));
        let restarted = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&restarted, "60");
        calls(&restarted, "/health", 1);
        let stderr = text(&runner.stop()).1;
        assert!(start_lanes(&restarted).is_empty(), "{stderr}");
        assert!(
            stderr.contains(&format!(
                "push_through ended at the weekly reset {reset_text}"
            )),
            "{stderr}"
        );

        // The next pass sees the deletion and forgets the expired authorization.
        rig.settings(&base);
        let deleted = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&deleted, "60");
        calls(&deleted, "/health", 1);
        let stderr = text(&runner.stop()).1;
        assert!(start_lanes(&deleted).is_empty(), "{stderr}");

        rig.settings(&config);
        let renewed = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&renewed, "60");
        calls(&renewed, "/asks", 1);
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&renewed), ["build"], "{stderr}");
    }
}

#[test]
fn plain_entry_without_a_reset_uses_first_edit_across_saves() {
    let rig = Rig::new();
    let config = format!(
        "push_through = [{{ account = \"codex\" }}]\n{}",
        settings(&rig)
    );
    rig.settings(&config);
    let boundary = wall_seconds() + 5;
    let path = rig.path("settings.toml");
    let written = UNIX_EPOCH + Duration::from_secs(boundary - WEEK);
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(written)
        .unwrap();
    rig.gauge("codex", 99.0, None);

    let (release, held) = mpsc::channel();
    let first_pass = Cell::new(true);
    let api = two_passes_with_demand(
        rig.basic(vec![lane("build", &["build-1", "build-2"], 1, 0)]),
        move |req| {
            if req.path == "/health" && first_pass.replace(false) {
                held.recv_timeout(WAIT).unwrap();
            }
        },
    );
    let runner = rig.run(&api, "1");
    calls(&api, "/starts", 1);
    assert!(wall_seconds() < boundary);
    calls(&api, "/health", 1);
    rig.settings(&format!("# Unrelated comment\n{config}"));
    until_passes(boundary);
    release.send(()).unwrap();
    calls(&api, "/health", 2);
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build"]);
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS, CODEX_ARGS]);
    assert_eq!(
        stderr.matches("codex pushed through").count(),
        1,
        "{stderr}"
    );
    let held = hold_lines(&stderr, "codex");
    assert_eq!(held.len(), 1, "{stderr}");
    assert!(
        held[0].contains("push_through ended one week after the settings edit"),
        "{stderr}"
    );

    // The comment save changed the file's age. The original edit still expires.
    let restarted = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&restarted, "60");
    calls(&restarted, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert!(start_lanes(&restarted).is_empty(), "{stderr}");
    assert!(
        stderr.contains("push_through ended one week after the settings edit"),
        "{stderr}"
    );
}

#[test]
fn deleting_the_entry_between_passes_withdraws_the_override() {
    let rig = Rig::new();
    let base = settings(&rig);
    rig.settings(&(entry("codex", &stamp(wall_seconds() + 86_400)) + &base));
    rig.gauge("codex", 99.0, None);
    let path = rig.path("settings.toml");
    let first_pass = Cell::new(true);
    let api = two_passes_with_demand(
        rig.basic(vec![lane("build", &["build-1", "build-2"], 1, 0)]),
        move |req| {
            if req.path == "/health" && first_pass.replace(false) {
                fs::write(&path, &base).unwrap();
            }
        },
    );
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build"]);
    assert_eq!(hold_lines(&stderr, "codex").len(), 1, "{stderr}");
    assert!(!stderr.contains("push_through ended"), "{stderr}");
}

#[test]
fn a_reset_before_the_edit_is_ignored_even_when_the_next_reset_is_reported() {
    let rig = Rig::new();
    let reset = wall_seconds() - 60;
    let config = entry("codex", &stamp(reset + 86_400)) + &settings(&rig);
    rig.settings(&config);
    // Codexbar is still reporting the previous reset as the runner starts.
    for reported in [reset, reset + WEEK] {
        rig.gauge("codex", 99.0, Some(&stamp(reported)));
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        if !start_lanes(&api).is_empty() {
            calls(&api, "/asks", 1);
        }
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api), ["build"], "{stderr}");
        assert!(stderr.contains("codex pushed through"), "{stderr}");
    }
}

#[test]
fn a_busy_push_through_state_keeps_ordinary_starts_and_recovers_on_retry() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let line = entry("codex", &stamp(wall_seconds() + 86_400));
    rig.settings(&(line + &settings(&rig)));
    rig.gauge("codex", 99.0, None);
    rig.gauge("claude:example", 20.0, None);
    let lock_path = rig.path("settings.toml.push-through.lock");
    let lock = fs::File::create(&lock_path).unwrap();
    lock.try_lock().unwrap();
    let (release, held) = mpsc::channel();
    let first_pass = Cell::new(true);
    let api = two_passes_with_demand(
        rig.basic(vec![lane_demand("build", 1), lane_demand("review", 1)]),
        move |req| {
            if req.path == "/health" && first_pass.replace(false) {
                held.recv_timeout(WAIT).unwrap();
            }
        },
    );
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    assert_eq!(start_lanes(&api), ["review"]);
    drop(lock);
    release.send(()).unwrap();
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["review", "build"], "{stderr}");
    assert!(stderr.contains("push_through unavailable"), "{stderr}");
    assert!(
        stderr.contains("settings.toml.push-through.lock"),
        "{stderr}"
    );
    assert!(stderr.contains("codex pushed through"), "{stderr}");
}

#[test]
fn a_weekly_reset_missed_while_the_runner_was_off_still_ends_the_entry() {
    let rig = Rig::new();
    let now = wall_seconds();
    let config = format!(
        "push_through = [{{ account = \"codex\" }}]\n{}",
        settings(&rig)
    );
    rig.settings(&config);
    fs::File::options()
        .write(true)
        .open(rig.path("settings.toml"))
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(now - 5 * 86_400))
        .unwrap();
    rig.gauge("codex", 99.0, Some(&stamp(now + 5 * 86_400)));
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert!(start_lanes(&api).is_empty(), "{stderr}");
    assert!(
        stderr.contains("push_through ended at a previous weekly reset"),
        "{stderr}"
    );
}

#[test]
fn a_fractional_reset_in_the_edits_second_ends_the_entry_across_restart() {
    for (fraction, missed) in [(".900Z", false), (".1000000001Z", true), (".900Z", true)] {
        let rig = Rig::new();
        let edit = wall_seconds() - 3_600;
        rig.push_through_written_at(
            r#"{ account = "codex" }"#,
            Duration::from_millis(edit * 1000 + 100),
        );

        // Read the reset itself, or first read the following week's reset after a restart.
        for reported in [if missed { edit + WEEK } else { edit }, edit + WEEK] {
            let reset = stamp(reported).replace('Z', fraction);
            rig.gauge("codex", 99.0, Some(&reset));
            let api = rig.basic(vec![lane_demand("build", 1)]).serve();
            let runner = rig.run(&api, "60");
            calls(&api, "/health", 1);
            let stderr = text(&runner.stop()).1;
            assert!(start_lanes(&api).is_empty(), "{stderr}");
            assert!(stderr.contains("push_through ended at"), "{stderr}");
        }
    }
}

#[test]
fn a_later_reading_cannot_revive_an_ended_entry_after_restart() {
    for legacy in [false, true] {
        let rig = Rig::new();
        let edit = wall_seconds() - 3_600;
        rig.push_through_written_at(r#"{ account = "codex" }"#, Duration::from_secs(edit));
        let later = edit + WEEK + 30;
        let earlier = edit + WEEK - 30;
        if legacy {
            fs::write(
                rig.path("settings.toml.push-through.json"),
                json!({"codex": {"until": null, "written_at": edit, "reset": stamp(later)}})
                    .to_string(),
            )
            .unwrap();
        }
        for reported in [if legacy { earlier } else { later }, earlier, edit + WEEK] {
            rig.gauge("codex", 99.0, Some(&stamp(reported)));
            let api = rig.basic(vec![lane_demand("build", 1)]).serve();
            let runner = rig.run(&api, "60");
            calls(&api, "/health", 1);
            let stderr = text(&runner.stop()).1;
            assert!(start_lanes(&api).is_empty(), "{stderr}");
            assert!(
                stderr.contains("push_through ended at a previous weekly reset"),
                "{stderr}"
            );
        }
    }
}

#[test]
fn a_reset_seen_with_the_state_lock_busy_is_replayed_before_authorizing() {
    for unreadable in [false, true] {
        let rig = Rig::new();
        let reset = wall_seconds() - 1;
        rig.push_through_written_at(
            r#"{ account = "codex" }"#,
            Duration::from_secs(reset - 3_600),
        );
        let reset = stamp(reset);
        rig.gauge("codex", 99.0, Some(&reset));
        let lock = fs::File::create(rig.path("settings.toml.push-through.lock")).unwrap();
        lock.try_lock().unwrap();
        let (release, held) = mpsc::channel();
        let first_pass = Cell::new(true);
        let api = two_passes_with_demand(rig.basic(vec![lane_demand("build", 1)]), move |req| {
            if req.path == "/health" && first_pass.replace(false) {
                held.recv_timeout(WAIT).unwrap();
            }
        });
        let runner = rig.run(&api, "1");
        calls(&api, "/health", 1);
        assert!(start_lanes(&api).is_empty());
        if unreadable {
            tool(&rig.path("bin"), "codexbar", "printf 'not JSON'");
        } else {
            rig.gauge("codex", 99.0, None);
        }
        drop(lock);
        release.send(()).unwrap();
        calls(&api, "/health", 2);
        let stderr = text(&runner.stop()).1;
        assert!(start_lanes(&api).is_empty(), "{stderr}");
        assert!(stderr.contains("push_through unavailable"), "{stderr}");
        assert!(
            stderr.contains(&format!("push_through ended at the weekly reset {reset}")),
            "{stderr}"
        );
    }
}

#[test]
fn an_observed_reset_survives_failed_replacement_and_a_killed_runner() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let reset = wall_seconds() - 1;
    rig.push_through_written_at(
        r#"{ account = "codex" }, { account = "claude:example" }"#,
        Duration::from_secs(reset - 3_600),
    );
    let reset = stamp(reset);
    rig.gauge("codex", 99.0, None);
    rig.gauge("claude:example", 99.0, None);
    let fresh_api = || {
        rig.basic(vec![lane_demand("build", 1), lane_demand("review", 1)])
            .serve()
    };
    let api = fresh_api();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build", "review"], "{stderr}");

    let state = rig.path("settings.toml.push-through.json");
    let backup = state.with_extension("backup");
    rig.gauge("codex", 99.0, Some(&reset));
    // Force a replacement failure after the runner has already loaded the old state.
    let blocked = state.clone();
    let saved = backup.clone();
    let api = StandIn::start({
        let api = rig.basic(vec![lane_demand("build", 1), lane_demand("review", 1)]);
        move |req, _| {
            if req.path == DEMAND {
                fs::rename(&blocked, &saved).unwrap();
                fs::create_dir(&blocked).unwrap();
            }
            api.answer(req)
        }
    });
    let mut runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    runner.0.as_mut().unwrap().kill().unwrap();
    let stderr = text(&runner.output()).1;
    assert!(start_lanes(&api).is_empty(), "{stderr}");
    assert!(stderr.contains("push_through unavailable"), "{stderr}");

    fs::remove_dir(&state).unwrap();
    fs::rename(&backup, &state).unwrap();
    rig.gauge("codex", 99.0, None);
    let api = fresh_api();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["review"], "{stderr}");
    assert!(
        stderr.contains(&format!("push_through ended at the weekly reset {reset}")),
        "{stderr}"
    );
}

#[test]
fn a_complete_gauge_response_keeps_its_reset_on_nonzero_exit() {
    let rig = Rig::new();
    let reset = wall_seconds() - 1;
    rig.push_through_written_at(
        r#"{ account = "codex" }"#,
        Duration::from_secs(reset - 3_600),
    );
    let reset = stamp(reset);
    rig.gauge("codex", 1.0, Some(&reset));
    tool(
        &rig.path("bin"),
        "codexbar",
        "cat \"$HOME/gauge-codex.json\"; exit 7",
    );
    for reason in ["exit status: 7", "99% weekly"] {
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let stderr = text(&runner.stop()).1;
        assert!(start_lanes(&api).is_empty(), "{stderr}");
        assert!(stderr.contains(reason), "{stderr}");
        assert!(
            stderr.contains(&format!("push_through ended at the weekly reset {reset}")),
            "{stderr}"
        );
        tool(&rig.path("bin"), "codexbar", CODEXBAR);
        rig.gauge("codex", 99.0, None);
    }
}

#[test]
fn an_edit_to_push_through_is_seen_only_on_the_next_pass() {
    let rig = Rig::new();
    let until = stamp(wall_seconds() + 7200);
    rig.gauge("codex", 99.0, Some(&until));
    let api = rig.basic(vec![lane_demand("build", 1)]);
    let (release, held) = mpsc::channel();
    let first_pass = Cell::new(true);
    let api = two_passes_with_demand(api, move |req| {
        if req.path == DEMAND && first_pass.replace(false) {
            held.recv_timeout(WAIT).unwrap();
        }
    });
    let runner = rig.run(&api, "1");
    calls(&api, DEMAND, 1);
    let config = entry("codex", &until) + &settings(&rig);
    rig.settings(&config);
    release.send(()).unwrap();
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build"]);
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS, CODEX_ARGS]);
    assert_eq!(hold_lines(&stderr, "codex").len(), 1, "{stderr}");
    assert!(stderr.contains("codex pushed through"), "{stderr}");
    let paths: Vec<_> = api.requests().into_iter().map(|req| req.path).collect();
    assert_eq!(
        paths
            .iter()
            .take_while(|path| !path.ends_with("/starts"))
            .filter(|path| *path == DEMAND)
            .count(),
        2
    );
    assert_eq!(settings(&rig), config);
}

#[test]
fn a_held_account_leaves_its_running_worker_to_finish() {
    let rig = Rig::new();
    fs::write(rig.path("home/hold-worker"), b"").unwrap();
    let worker = rig.path("home/let-worker-finish");
    let next_read = rig.path("home/second-gauge-ready");
    let updated = rig.path("home/gauge-updated");
    // Block the gauge so the stand-in API can still answer the worker's claim.
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            r#"if [ -f "$HOME/gauge-calls" ]; then
    touch "$HOME/second-gauge-ready"
    i=0
    while [ ! -f "$HOME/gauge-updated" ] && [ "$i" -lt 600 ]; do
        sleep .05
        i=$((i + 1))
    done
    [ -f "$HOME/gauge-updated" ] || exit 1
fi
{CODEXBAR}"#
        ),
    );
    let mut api = rig.basic(vec![lane_demand("build", 2)]);
    api.demand["lanes"][0]["capacity_left"] = json!(1);
    api.copy_age = None;
    let api = two_passes_with_demand(api, |_| {});
    let runner = rig.run(&api, "1");
    let claim = calls(&api, "/claims", 1).remove(0).json();
    let launch = claim["launch"].as_str().unwrap();
    let ready = rig.path(&format!("trees/build/{launch}/worker-ready"));
    until(|| (next_read.exists() && ready.exists()).then_some(()));
    rig.gauge("codex", 95.0, None);
    fs::write(updated, b"").unwrap();
    calls(&api, "/v1/copies", 2);
    let stderr = text(&runner.stop()).1;
    let finished_on_its_own = requests(&api, "/asks");
    fs::write(worker, b"").unwrap();
    calls(&api, "/asks", 1);
    assert!(finished_on_its_own.is_empty());
    assert_eq!(start_lanes(&api), ["build"]);
    assert_eq!(requests(&api, "/claims").len(), 1);
    let held = hold_lines(&stderr, "codex");
    assert_eq!(held.len(), 1, "{stderr}");
    assert!(held[0].contains("95% weekly"), "{stderr}");
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS, CODEX_ARGS]);
    assert!(requests(&api, "/release").is_empty());
}

#[test]
fn nonzero_exit_and_missing_weekly_number_are_held_and_read_again() {
    for (script, reason) in [
        ("exit 7", "exit status: 7"),
        (
            r#"printf '[{"usage":{"primary":{"usedPercent":10},"secondary":{"usedPercent":"94"}}},{"usage":{"secondary":{"usedPercent":10}}}]\n'; exit 0"#,
            "no number at usage.secondary.usedPercent",
        ),
    ] {
        let rig = Rig::new();
        let reset = stamp(wall_seconds() + 7200);
        rig.gauge("codex", 0.0, Some(&reset));
        tool(
            &rig.path("bin"),
            "codexbar",
            &format!(
                r#"if [ ! -f "$HOME/gauge-recovered" ]; then
    printf '%s | %s\n' "$*" "${{CLAUDE_CONFIG_DIR:-none}}" >> "$HOME/gauge-calls"
    printf 'stand-in stderr\nmore stderr\n' >&2
    {script}
fi
{CODEXBAR}"#
            ),
        );
        let api = rig.basic(vec![lane_demand("build", 1)]);
        let recovered = rig.path("home/gauge-recovered");
        let first_pass = Cell::new(true);
        let api = two_passes_with_demand(api, move |req| {
            if req.path == "/health" && first_pass.replace(false) {
                fs::write(&recovered, b"").unwrap();
            }
        });
        let runner = rig.run(&api, "1");
        calls(&api, "/asks", 1);
        let stderr = text(&runner.stop()).1;
        let held = hold_lines(&stderr, "codex");
        assert_eq!(held.len(), 1, "{stderr}");
        for detail in [reason, "stand-in stderr", "more stderr"] {
            assert!(held[0].contains(detail), "{detail}: {stderr}");
        }
        assert_eq!(rig.gauge_calls(), [CODEX_ARGS, CODEX_ARGS]);
        assert_eq!(start_lanes(&api), ["build"]);
        let paths: Vec<_> = api.requests().into_iter().map(|req| req.path).collect();
        assert_eq!(
            paths
                .iter()
                .take_while(|path| !path.ends_with("/starts"))
                .filter(|path| *path == DEMAND)
                .count(),
            2
        );
    }
}

#[test]
fn unreadable_gauge_holds_only_when_there_is_no_live_entry() {
    let rig = Rig::new();
    let base = settings(&rig);
    let until = stamp(wall_seconds() + 86_400);
    tool(&rig.path("bin"), "codexbar", "printf 'not JSON'");
    for (config, starts) in [
        (base.clone(), false),
        (entry("codex", &until) + &base, true),
    ] {
        rig.settings(&config);
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        if starts {
            calls(&api, "/asks", 1);
        }
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api).len(), usize::from(starts), "{stderr}");
        assert_eq!(
            hold_lines(&stderr, "codex").len(),
            usize::from(!starts),
            "{stderr}"
        );
        assert_eq!(stderr.contains("codex pushed through"), starts, "{stderr}");
        assert!(stderr.contains("invalid codexbar JSON"), "{stderr}");
    }
}

#[test]
fn deadline_kills_the_gauge_group_preserves_stderr_and_reads_again() {
    let rig = Rig::new();
    let reset = wall_seconds() - 1;
    let reset_text = stamp(reset);
    rig.push_through_written_at(
        r#"{ account = "codex" }"#,
        Duration::from_secs(reset - 3_600),
    );
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            r#"if [ ! -f "$HOME/gauge-recovered" ]; then
    printf '%s | %s\n' "$*" "${{CLAUDE_CONFIG_DIR:-none}}" >> "$HOME/gauge-calls"
    echo 'waiting on provider' >&2
    printf '[{{"usage":{{"secondary":{{"usedPercent":1,"resetsAt":"{reset_text}"}}}}}}]\n'
    sleep 38 &
    child=$!
    printf '%s %s\n' "$$" "$child" > "$HOME/gauge-pids"
    wait "$child"
    exit 0
fi
{CODEXBAR}"#
        ),
    );
    let api = rig.basic(vec![lane_demand("build", 1)]);
    let recovered = rig.path("home/gauge-recovered");
    let (done, waited) = mpsc::channel();
    let first_pass = Cell::new(true);
    let api = two_passes_with_demand(api, move |req| {
        if req.path == "/health" && first_pass.replace(false) {
            fs::write(&recovered, b"").unwrap();
            done.send(Instant::now()).unwrap();
        }
    });
    let began = Instant::now();
    let runner = rig.run(&api, "1");
    let pids = until(|| {
        let text = fs::read_to_string(rig.path("home/gauge-pids")).ok()?;
        let (group, child) = text.trim_end().split_once(' ')?;
        Some((group.parse::<u32>().ok()?, child.parse::<u32>().ok()?))
    });
    let pgid = Command::new("ps")
        .args(["-o", "pgid=", "-p", &pids.1.to_string()])
        .output()
        .unwrap();
    assert!(pgid.status.success());
    assert_eq!(text(&pgid).0.trim(), pids.0.to_string());
    let time = waited.recv_timeout(Duration::from_secs(40)).unwrap();
    assert!(time.duration_since(began) >= Duration::from_secs(30));
    for pid in [pids.0, pids.1] {
        until(|| {
            let status = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            let state = text(&status).0;
            (!status.status.success() || state.trim().starts_with('Z')).then_some(())
        });
    }
    // The provider would have finished after 38s if left alone.
    assert!(began.elapsed() < Duration::from_secs(38));
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    let held = hold_lines(&stderr, "codex");
    assert_eq!(held.len(), 1, "{stderr}");
    for detail in [
        "30-second deadline",
        "waiting on provider",
        &format!("push_through ended at the weekly reset {reset_text}"),
    ] {
        assert!(held[0].contains(detail), "{detail}: {stderr}");
    }
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS, CODEX_ARGS]);
    assert_eq!(start_lanes(&api), ["build"]);
}

#[test]
fn an_interrupt_is_observed_between_gauges_and_before_the_first_start() {
    for (provider, expected_calls) in [("codex", 1), ("claude", 2)] {
        let rig = Rig::new();
        rig.profiles(&[("review", "example")]);
        tool(
            &rig.path("bin"),
            "codexbar",
            &format!(
                r#"if [ "$3" = "{provider}" ]; then
    touch "$HOME/gauge-ready"
    i=0
    while [ ! -f "$HOME/gauge-release" ] && [ "$i" -lt 100 ]; do
        sleep .05
        i=$((i+1))
    done
fi
{CODEXBAR}"#
            ),
        );
        let api = rig
            .basic(vec![lane_demand("build", 1), lane_demand("review", 1)])
            .serve();
        let runner = rig.run(&api, "60");
        until(|| rig.path("home/gauge-ready").exists().then_some(()));
        runner.interrupt();
        fs::write(rig.path("home/gauge-release"), b"").unwrap();
        runner.finish();
        assert_eq!(rig.gauge_calls().len(), expected_calls);
        assert!(start_lanes(&api).is_empty());
        assert!(requests(&api, "/health").is_empty());
    }
}

#[test]
fn once_prints_counts_without_reading_a_weekly_gauge() {
    let rig = Rig::new();
    rig.gauge("codex", 99.0, None);
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let out = rig
        .cmd(&api)
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("build: start 1 for build-1"));
    assert!(rig.gauge_calls().is_empty());
    assert!(start_lanes(&api).is_empty());
}
