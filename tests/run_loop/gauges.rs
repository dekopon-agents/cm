use super::*;
use time::OffsetDateTime;

const CODEX_ARGS: &str = "usage --provider codex --json | none";

impl Rig {
    pub(super) fn profiles(&self, profiles: &[(&str, &str)]) {
        let mut lanes = vec![("build", "codex-exec", "model-a", "high")];
        lanes.extend(
            profiles
                .iter()
                .map(|&(lane, _)| (lane, "claude-print", "claude-model-b", "low")),
        );
        self.configure(&lanes);
        let mut settings = default_harnesses();
        settings.push_str(&self.lane_settings("build", ""));
        for &(lane, profile) in profiles {
            create(&self.path(&format!("home/.claude-{profile}")));
            settings.push_str(&self.lane_settings(lane, &format!("profiles = [{profile:?}]")));
        }
        self.settings(&settings);
    }

    fn gauge(&self, account: &str, used: f64, reset: Option<&str>) {
        let mut weekly = json!({ "usedPercent": used, "windowMinutes": 10080 });
        if let Some(reset) = reset {
            weekly["resetsAt"] = json!(reset);
        }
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

pub(super) fn stamp(seconds: u64) -> String {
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

fn override_entry(account: &str, used: f64, until: &str) -> String {
    format!("gauge_override = [{{ account = {account:?}, used = {used}, until = {until:?} }}]\n")
}

/// Two passes with demand on one Claude lane, with `gauge` as codexbar's answer, or an
/// unreadable one without it. Returns the lanes started and the log.
fn two_claude_passes(entries: &str, gauge: Option<f64>) -> (Vec<String>, String) {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    match gauge {
        Some(used) => rig.gauge("claude:example", used, None),
        None => fs::write(rig.path("home/gauge-claude:example.json"), "bad JSON").unwrap(),
    }
    rig.settings(&(entries.to_owned() + &settings(&rig)));
    let cards = vec![lane("review", &["one", "two", "three"], 1, 0)];
    let api = two_passes_with_demand(rig.basic(cards), |_| {});
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    let started = start_lanes(&api);
    calls(&api, "/asks", started.len());
    let log = text(&runner.stop()).1;
    let reads = if gauge.is_some() { 2 } else { 4 };
    assert_eq!(
        rig.gauge_calls(),
        vec![rig.claude_args("example"); reads],
        "{log}"
    );
    (started, log)
}

fn owner_notes(log: &str) -> Vec<&str> {
    run_lines(log)
        .filter(|line| line.starts_with("cm run: owner note:"))
        .collect()
}

#[test]
fn an_unread_gauge_with_a_live_override_starts_and_says_so_once() {
    let until = stamp(wall_seconds() + 3600);
    let (started, log) = two_claude_passes(&override_entry("claude:example", 71.0, &until), None);
    assert_eq!(started, ["review", "review"], "{log}");
    let notes = owner_notes(&log);
    assert_eq!(notes.len(), 1, "{log}");
    for detail in ["gauge_override", "claude:example", "71%", &until] {
        assert!(notes[0].contains(detail), "{detail}: {log}");
    }
    assert!(!log.contains("No new starts"), "{log}");
    assert!(hold_lines(&log, "claude:example").is_empty(), "{log}");
}

#[test]
fn an_unread_gauge_without_its_own_override_holds() {
    let until = stamp(wall_seconds() + 3600);
    for entries in [String::new(), override_entry("codex", 1.0, &until)] {
        let (started, log) = two_claude_passes(&entries, None);
        assert!(started.is_empty(), "{log}");
        let notes = owner_notes(&log);
        assert_eq!(notes.len(), 1, "{log}");
        assert!(
            notes[0].contains(
                "No new starts on claude:example until the gauge reads again, even with push_through."
            ),
            "{log}"
        );
        assert!(!log.contains("gauge_override"), "{log}");
    }
}

#[test]
fn a_real_reading_wins_over_an_override_on_either_side_of_the_ceiling() {
    let until = stamp(wall_seconds() + 3600);
    let (started, log) =
        two_claude_passes(&override_entry("claude:example", 71.0, &until), Some(95.0));
    assert!(started.is_empty(), "{log}");
    let holds = hold_lines(&log, "claude:example");
    assert_eq!(holds.len(), 1, "{log}");
    assert!(
        holds[0].contains(
            "(claude:example weekly gauge: 95% weekly, codexbar gave no resetsAt, ceiling 90%)"
        ),
        "{log}"
    );
    assert!(owner_notes(&log).is_empty(), "{log}");
    assert!(!log.contains("gauge_override"), "{log}");

    let (started, log) =
        two_claude_passes(&override_entry("claude:example", 95.0, &until), Some(71.0));
    assert_eq!(started, ["review", "review"], "{log}");
    assert!(!log.contains("gauge_override"), "{log}");
}

#[test]
fn an_expired_override_or_one_at_the_ceiling_holds_with_one_note() {
    let now = wall_seconds();
    let (past, future) = (stamp(now - 60), stamp(now + 3600));
    for (used, until, said) in [
        (71.0, &past, format!("gauge_override ended at {past}")),
        (
            90.0,
            &future,
            format!("gauge_override 90% until {future} is not below the ceiling"),
        ),
    ] {
        let entries =
            entry("claude:example", &future) + &override_entry("claude:example", used, until);
        let (started, log) = two_claude_passes(&entries, None);
        assert!(started.is_empty(), "{log}");
        let notes = owner_notes(&log);
        assert_eq!(notes.len(), 1, "{log}");
        for detail in [&said, "claude:example", "No new starts"] {
            assert!(notes[0].contains(detail), "{detail}: {log}");
        }
        let holds = hold_lines(&log, "claude:example");
        assert_eq!(holds.len(), 1, "{log}");
        assert!(holds[0].contains("weekly gauge unread"), "{log}");
        assert!(holds[0].contains("the gauge was not read"), "{log}");
    }
}

#[test]
fn an_override_ending_during_a_stretch_is_said_once_and_holds_the_next_pass() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let gauge = rig.path("home/gauge-claude:example.json");
    fs::write(&gauge, "bad JSON").unwrap();
    let base = settings(&rig);
    let now = wall_seconds();
    let (live, ended) = (stamp(now + 3600), stamp(now - 60));
    rig.settings(&(override_entry("claude:example", 71.0, &live) + &base));
    let api = rig.basic(vec![lane("review", &["one", "two", "three"], 1, 0)]);
    let file = rig.path("settings.toml");
    let expired = override_entry("claude:example", 71.0, &ended) + &base;
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            pass.set(pass.get() + 1);
            match pass.get() {
                2 => fs::write(&file, &expired).unwrap(),
                4 => fs::write(&gauge, r#"[{"usage":{"secondary":{"usedPercent":95}}}]"#).unwrap(),
                _ => {}
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, DEMAND, 2);
    assert_eq!(rig.status()["unread"], json!([]));
    calls(&api, DEMAND, 4);
    assert_eq!(rig.status()["unread"], json!(["claude:example"]));
    calls(&api, "/health", 5);
    calls(&api, "/asks", 2);
    let log = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["review", "review"], "{log}");
    let notes = owner_notes(&log);
    assert_eq!(notes.len(), 2, "{log}");
    assert!(notes[0].contains(&format!("71% until {live}")), "{log}");
    assert!(notes[1].contains(&format!("ended at {ended}")), "{log}");
    let again = "cm run: claude:example weekly gauge reads again";
    assert_eq!(log.matches(again).count(), 1, "{log}");
}

#[test]
fn an_override_ending_during_client_setup_holds_the_first_start() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    fs::write(rig.path("home/gauge-claude:example.json"), "bad JSON").unwrap();
    let api = rig.basic(vec![lane_demand("review", 2)]);
    let (release, held) = mpsc::channel();
    let api = StandIn::start(move |req, _| {
        if req.path == EVENTS {
            held.recv_timeout(WAIT).unwrap();
        }
        api.answer(req)
    });
    let boundary = wall_seconds() + 5;
    let end = stamp(boundary);
    rig.settings(&(override_entry("claude:example", 71.0, &end) + &settings(&rig)));
    let runner = rig.run(&api, "60");
    calls(&api, EVENTS, 1);

    during_client_setup(&rig, release, || {
        assert!(
            wall_seconds() < boundary,
            "client setup must start before the override ends"
        );
        until_passes(boundary);
    });

    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.status()["unread"], json!(["claude:example"]));
    assert!(start_lanes(&api).is_empty(), "{log}");
    let notes = owner_notes(&log);
    assert_eq!(notes.len(), 1, "{log}");
    assert!(notes[0].contains("gauge_override stands in"), "{log}");
    let holds = hold_lines(&log, "claude:example");
    assert_eq!(holds.len(), 1, "{log}");
    assert!(
        holds[0].contains(&format!("gauge_override ended at {end}")),
        "{log}"
    );
}

#[test]
fn malformed_gauge_override_entries_refuse_all_starts_by_name() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let base = settings(&rig);
    let until = stamp(wall_seconds() + 3600);
    let eight_days = stamp(wall_seconds() + 8 * 86_400);
    let good = format!(r#"account = "claude:example", until = {until:?}"#);
    for (entries, details) in [
        (
            r#""claude:example""#.to_owned(),
            &["entry 1", "expected a table"][..],
        ),
        (
            format!("{{ {good} }}"),
            &["entry 1", "claude:example", "used is required"],
        ),
        (
            format!("{{ {good}, used = 120 }}"),
            &["claude:example", "used 120 must be a number from 0 to 100"],
        ),
        (
            format!("{{ {good}, used = -1 }}"),
            &["used -1 must be a number from 0 to 100"],
        ),
        (
            format!("{{ {good}, used = nan }}"),
            &["used nan must be a number from 0 to 100"],
        ),
        (
            format!(r#"{{ {good}, used = "71" }}"#),
            &["used \"71\" must be a number from 0 to 100"],
        ),
        (
            format!("{{ {good}, used = 71, ceiling = 99 }}"),
            &["claude:example", "unknown key", "ceiling"],
        ),
        (
            format!("{{ {good}, used = 71 }}, {{ {good}, used = 72 }}"),
            &["entry 2", "named twice"],
        ),
        (
            format!(r#"{{ account = "claude:unknown", used = 71, until = {until:?} }}"#),
            &["claude:unknown", "no lane in the lane table"],
        ),
        (
            format!(r#"{{ account = "claude:example", used = 71, until = {eight_days:?} }}"#),
            &["claude:example", &eight_days, "more than seven days"],
        ),
        (
            r#"{ account = "other", used = 120, until = "soon", extra = 1 }"#.to_owned(),
            &["no lane in the lane table", "used 120", "RFC 3339", "extra"],
        ),
    ] {
        let details = [&["settings: settings.toml: gauge_override entry"], details].concat();
        refuses_all_starts(
            &rig,
            &format!("gauge_override = [{entries}]\n{base}"),
            &details,
        );
    }
    // Problems in both lists are reported together.
    refuses_all_starts(
        &rig,
        &format!("push_through = ['codex']\ngauge_override = ['codex']\n{base}"),
        &[
            "settings: settings.toml: push_through entry 1",
            "gauge_override entry 1",
        ],
    );
}

fn refuses_all_starts(rig: &Rig, settings: &str, details: &[&str]) {
    rig.settings(settings);
    let api = rig
        .basic(vec![lane_demand("build", 1), lane_demand("review", 1)])
        .serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    for detail in details {
        assert!(stderr.contains(detail), "{detail}: {stderr}");
    }
    assert!(start_lanes(&api).is_empty(), "{stderr}");
    assert!(rig.gauge_calls().is_empty(), "{stderr}");
}

fn start_lanes(api: &StandIn) -> Vec<String> {
    requests(api, "/starts")
        .iter()
        .map(|req| req.path.split('/').nth(5).unwrap().to_owned())
        .collect()
}

fn hold_lines(stderr: &str, account: &str) -> Vec<String> {
    let marker = format!(" held ({account} weekly gauge:");
    stderr
        .lines()
        .filter(|line| line.contains(&marker))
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
        let lanes: Vec<_> = held_lanes.split(", ").collect();
        assert_eq!(lines.len(), lanes.len(), "{stderr}");
        for (line, lane) in lines.iter().zip(lanes) {
            for detail in [
                format!("{lane} held"),
                format!("{ceiling}% weekly"),
                format!("ceiling {ceiling}%"),
                reset.clone(),
            ] {
                assert!(line.contains(&detail), "{detail}: {stderr}");
            }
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
                "claude-model-b low"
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
fn push_through_is_tied_to_the_same_reset_in_both_directions() {
    let rig = Rig::new();
    let base = settings(&rig);
    let reset = wall_seconds() + 7200;
    let reset_text = stamp(reset);
    rig.gauge("codex", 99.0, Some(&reset_text));
    for (offset, expected) in [
        (0, None),
        (59, None),
        (-59, None),
        (60, None),
        (-60, None),
        (61, Some("more than one hour")),
        (-61, Some("more than one hour")),
        (-121, Some("entry lapsed")),
    ] {
        let until = stamp(reset.checked_add_signed(offset * 60).unwrap());
        let config = entry("codex", &until) + &base;
        rig.settings(&config);
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        if expected.is_none() {
            calls(&api, "/asks", 1);
        }
        let stderr = text(&runner.stop()).1;
        let held = hold_lines(&stderr, "codex");
        match expected {
            Some(reason) => {
                assert!(start_lanes(&api).is_empty());
                assert_eq!(held.len(), 1, "{stderr}");
                for detail in [
                    reason,
                    &until,
                    &reset_text,
                    "99% weekly",
                    "ceiling 95%",
                    "build held",
                ] {
                    assert!(held[0].contains(detail), "{detail}: {stderr}");
                }
            }
            None => {
                assert_eq!(start_lanes(&api), ["build"]);
                assert!(held.is_empty(), "{stderr}");
                assert!(stderr.contains("codex pushed through"), "{stderr}");
            }
        }
        assert_eq!(settings(&rig), config);
    }
}

#[test]
fn only_codex_needs_a_matching_reset_to_push_through() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let until = stamp(wall_seconds() + 7200);
    rig.settings(&format!(
        "push_through = [{{ account = 'codex', until = '{until}' }}, \
                         {{ account = 'claude:example', until = '{until}' }}]\n{}",
        settings(&rig)
    ));
    let next_week = stamp(wall_seconds() + 7 * 86_400);
    for (reset, reason) in [
        (None, "no reset is known"),
        (Some("in two hours"), "no reset is known"),
        (Some(next_week.as_str()), "more than one hour"),
    ] {
        rig.gauge("codex", 99.0, reset);
        rig.gauge("claude:example", 99.0, reset);
        let api = rig
            .basic(vec![lane_demand("build", 1), lane_demand("review", 1)])
            .serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        assert_eq!(start_lanes(&api), ["review"]);
        calls(&api, "/asks", 1);
        let stderr = text(&runner.stop()).1;
        assert!(stderr.contains("claude:example pushed through"), "{stderr}");
        let held = hold_lines(&stderr, "codex");
        assert_eq!(held.len(), 1, "{stderr}");
        assert!(
            held[0].contains(reason) && held[0].contains(&until),
            "{stderr}"
        );
    }
}

#[test]
fn malformed_push_through_entries_refuse_all_starts_by_name() {
    let rig = Rig::new();
    let base = settings(&rig);
    let until = stamp(wall_seconds() + 7200);
    for (entries, details) in [
        (
            r#""codex""#.to_owned(),
            &["entry 1", "codex", "expected a table"][..],
        ),
        (
            r#"{ account = "codex" }"#.to_owned(),
            &["entry 1", "codex", "until is required"],
        ),
        (
            format!(r#"{{ until = {until:?} }}"#),
            &["entry 1", "account is required"],
        ),
        (
            format!(r#"{{ account = "codex", until = {until:?}, extra = true }}"#),
            &["codex", "unknown key", "extra"],
        ),
        (
            r#"{ account = "codex", until = "2026-12-11T12:00:00" }"#.to_owned(),
            &["codex", "RFC 3339", "2026-12-11T12:00:00"],
        ),
        (
            format!(
                r#"{{ account = "codex", until = {until:?} }}, {{ account = "codex", until = {until:?} }}"#
            ),
            &["entry 2", "codex", "named twice"],
        ),
        (
            format!(r#"{{ account = "claude:unknown", until = {until:?} }}"#),
            &["claude:unknown", "no lane in the lane table"],
        ),
        (
            format!(r#""codex", {{ account = "other", until = {until:?}, extra = true }}"#),
            &[
                "entry 1",
                "entry 2",
                "other",
                "no lane in the lane table",
                "unknown key",
            ],
        ),
    ] {
        rig.settings(&format!("push_through = [{entries}]\n{base}"));
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let stderr = text(&runner.stop()).1;
        assert!(
            stderr.contains("settings: settings.toml: push_through"),
            "{stderr}"
        );
        for detail in details {
            assert!(stderr.contains(detail), "{detail}: {stderr}");
        }
        assert!(start_lanes(&api).is_empty());
        assert!(rig.gauge_calls().is_empty());
    }
}

#[test]
fn rejected_entries_keep_the_reasons_lanes_have_no_account() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("reserved", "claude-print", "claude-model-b", "high"),
        ("unconfigured", "claude-print", "claude-model-b", "high"),
        ("unsupported", "claude-cli", "model-b", "high"),
    ]);
    let until = stamp(wall_seconds() + 7200);
    rig.settings(
        &(entry("claude:memory", &until)
            + &default_harnesses()
            + &rig.lane_settings("build", "")
            + &rig.lane_settings("reserved", r#"profiles = ["memory"]"#)),
    );
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    for detail in [
        r#"push_through entry 1 ("claude:memory"): no lane in the lane table has account"#,
        r#"reserved: refused Claude profile "memory""#,
        "unconfigured: no Claude profile in settings",
        "unsupported: unsupported harness claude-cli",
    ] {
        assert!(stderr.contains(detail), "{detail}: {stderr}");
    }
    assert!(start_lanes(&api).is_empty());
    assert!(rig.gauge_calls().is_empty());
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

// Install the FIFO before releasing the previous response. The writer can
// open only once the loop is reading the token for its next start.
pub(super) fn during_client_setup(rig: &Rig, release: mpsc::Sender<()>, action: impl FnOnce()) {
    use rustix::fs::{Mode, OFlags, open};
    use std::io::Write;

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
    // A child another test starts meanwhile must not hold the FIFO open past our close.
    let writer = until(|| {
        match open(
            &token,
            OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(writer) => Some(writer),
            Err(rustix::io::Errno::NXIO) => None,
            Err(error) => panic!("opening test FIFO: {error}"),
        }
    });
    action();
    let contents = fs::read(&saved).unwrap();
    fs::rename(saved, token).unwrap();
    fs::File::from(writer).write_all(&contents).unwrap();
}

fn crossing_boundary_during_client_setup(until_first: bool) {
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

    during_client_setup(&rig, release, || {
        assert!(
            wall_seconds() < boundary,
            "client setup must start before the boundary"
        );
        until_passes(boundary);
    });

    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert!(start_lanes(&api).is_empty(), "{stderr}");
    assert!(!rig.path("trees.noindex/build").exists());
    assert!(!stderr.contains("pushed through"), "{stderr}");
    let lines = hold_lines(&stderr, "codex");
    assert_eq!(lines.len(), 1, "{stderr}");
    let (reason, time) = if until_first {
        ("entry lapsed", &entry_end)
    } else {
        ("weekly reset has passed", &weekly_reset)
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
        ("review", "claude-print", "claude-model-b", "low"),
    ]);
    create(&rig.path("home/.claude-example"));
    let base = default_harnesses()
        + &rig.lane_settings("build", "")
        + &rig.lane_settings("second", "")
        + &rig.lane_settings("review", r#"profiles = ["example"]"#);
    let mut api = rig.basic(vec![
        lane_demand("build", 2),
        lane_demand("second", 1),
        lane_demand("review", 1),
        lane("faulted", &[], 1, 0),
    ]);
    api.events[0]["at"] = json!(rig.now - 90_000);
    for seq in 2..5 {
        api.events
            .push(start_event(seq, "faulted", rig.now - 90_000));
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
    assert!(!rig.path("trees.noindex/build").exists());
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
        ("entry lapsed", &until)
    } else {
        ("weekly reset has passed", &reset)
    };
    for (line, lane) in held.iter().zip(["build held", "second held"]) {
        for detail in [reason, time, lane] {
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
    assert!(requests(&api, "/stalls").is_empty(), "{stderr}");
    for duty in ["/faulted/faults", "/review/starts"] {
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
fn unchanged_entries_cannot_authorize_the_next_week_even_after_restart() {
    for (offset, start_first_week, next_reason) in [
        (0, true, "entry lapsed"),
        (2 * 86_400, false, "more than one hour"),
    ] {
        let rig = Rig::new();
        let api = rig.basic(vec![lane("build", &["build-1", "build-2"], 1, 0)]);
        let (release, held) = mpsc::channel();
        let demands = Cell::new(0);
        let api = StandIn::start(move |req, _| {
            if req.path == DEMAND {
                demands.set(demands.get() + 1);
                match demands.get() {
                    2 => held.recv_timeout(WAIT).unwrap(),
                    3.. => return (200, json!({"lanes": []}).to_string()),
                    _ => {}
                }
            }
            api.answer(req)
        });
        let reset = wall_seconds() + 5;
        let until = stamp(reset + offset);
        let next_reset = stamp(reset + 7 * 86_400);
        let config = entry("codex", &until) + &settings(&rig);
        rig.settings(&config);
        rig.gauge("codex", 99.0, Some(&stamp(reset)));
        let runner = rig.run(&api, "1");
        if start_first_week {
            calls(&api, "/starts", 1);
            assert!(
                wall_seconds() < reset,
                "the first-week start must be sent before the reset"
            );
        }
        calls(&api, DEMAND, 2);
        // The stand-in has already generated the first pass from the old gauge.
        assert_eq!(start_lanes(&api).len(), usize::from(start_first_week));
        until_passes(reset);
        rig.gauge("codex", 99.0, Some(&next_reset));
        release.send(()).unwrap();
        calls(&api, "/health", 2);
        if start_first_week {
            calls(&api, "/asks", 1);
        }
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api).len(), usize::from(start_first_week));
        assert_eq!(rig.gauge_calls(), [CODEX_ARGS, CODEX_ARGS]);
        assert_eq!(settings(&rig), config);

        let restarted = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&restarted, "60");
        calls(&restarted, "/health", 1);
        let after_restart = text(&runner.stop()).1;
        assert!(start_lanes(&restarted).is_empty());
        let restarted_held = hold_lines(&after_restart, "codex");
        assert_eq!(restarted_held.len(), 1, "{after_restart}");
        assert!(
            restarted_held[0].contains(next_reason) && restarted_held[0].contains(&next_reset),
            "{after_restart}"
        );
        let lines = hold_lines(&stderr, "codex");
        assert_eq!(lines.len(), 1, "{stderr}");
        if start_first_week {
            assert!(
                lines[0].contains(next_reason) && lines[0].contains(&next_reset),
                "{stderr}"
            );
            assert_eq!(
                stderr.matches("codex pushed through").count(),
                1,
                "{stderr}"
            );
        } else {
            assert!(
                stderr.contains("more than one hour") && stderr.contains(&stamp(reset)),
                "{stderr}"
            );
            assert!(!stderr.contains(&next_reset), "{stderr}");
        }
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
    check_running_worker(
        r#"[{"usage":{"secondary":{"usedPercent":95}}}]"#,
        "weekly gauge: 95% weekly",
        2,
    );
    check_running_worker("[]", "weekly gauge: weekly gauge unread", 3);
}

fn check_running_worker(reading: &str, reason: &str, calls_expected: usize) {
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
    let ready = rig.path(&format!("trees.noindex/build/{launch}/worker-ready"));
    until(|| (next_read.exists() && ready.exists()).then_some(()));
    fs::write(rig.path("home/gauge-codex.json"), reading).unwrap();
    fs::write(updated, b"").unwrap();
    calls(&api, "/v1/copies", 2);
    let stderr = text(&runner.stop()).1;
    let finished_on_its_own = requests(&api, "/asks");
    fs::write(worker, b"").unwrap();
    calls(&api, "/asks", 1);
    assert!(finished_on_its_own.is_empty());
    assert_eq!(start_lanes(&api), ["build"]);
    assert_eq!(requests(&api, "/claims").len(), 1);
    let held: Vec<_> = run_lines(&stderr)
        .filter(|line| line.contains("build held (codex "))
        .collect();
    assert_eq!(held.len(), 1, "{stderr}");
    assert!(held[0].contains(reason), "{stderr}");
    assert_eq!(rig.gauge_calls(), vec![CODEX_ARGS; calls_expected]);
    assert!(requests(&api, "/release").is_empty());
}

#[test]
fn an_observed_weekly_hold_includes_full_lanes_and_respects_lane_faults() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("other", "codex-exec", "model-a", "high"),
        ("paused", "codex-exec", "model-a", "high"),
        ("pending", "codex-exec", "model-a", "high"),
    ]);
    rig.gauge("codex", 98.0, None);
    let mut api = rig.basic(vec![
        lane("build", &["full"], 0, 0),
        lane("other", &["ready"], 1, 0),
        lane("paused", &["fault"], 0, 0),
        lane("pending", &["in-flight"], 1, 1),
    ]);
    api.events[0]["at"] = json!(rig.now - 2 * 86400);
    let api = StandIn::start(move |req, _| {
        if req.path == BOARD {
            return (
                200,
                board(json!([{"lane": "paused", "paused": true}])).to_string(),
            );
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    let holds = hold_lines(&stderr, "codex");
    assert_eq!(holds.len(), 2, "{stderr}");
    assert!(holds[0].contains("build held"), "{stderr}");
    assert!(holds[1].contains("other held"), "{stderr}");
    assert!(!stderr.contains("pending held"), "{stderr}");
    assert!(
        stderr.contains("paused held (fault: lane is paused)"),
        "{stderr}"
    );
    assert!(requests(&api, "/starts").is_empty());
    let stalls = requests(&api, "/stalls");
    assert_eq!(stalls.len(), 1, "{stderr}");
    assert_eq!(stalls[0].json()["card"], "fault");
}

#[test]
fn a_good_retry_starts_in_the_same_pass_without_a_note() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            r#"if [ ! -f "$HOME/gauge-calls" ]; then
    printf '%s | %s\n' "$*" "${{CLAUDE_CONFIG_DIR:-none}}" >> "$HOME/gauge-calls"
    echo 'invalid JSON'
    exit 0
fi
{CODEXBAR}"#
        ),
    );
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS; 2]);
    assert_eq!(start_lanes(&api), ["build"]);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert!(
        !log.contains("owner note:") && !log.contains("reads again"),
        "{log}"
    );
    assert!(hold_lines(&log, "codex").is_empty(), "{log}");
}

#[test]
fn one_owner_note_per_account_while_other_accounts_keep_starting() {
    let rig = Rig::new();
    rig.profiles(&[("review", "shared"), ("test", "shared")]);
    let reset = stamp(wall_seconds() + 7200);
    rig.settings(&(entry("claude:shared", &reset) + &settings(&rig)));
    let gauge = rig.path("home/gauge-claude:shared.json");
    fs::write(&gauge, "[]").unwrap();
    let api = rig.basic(vec![
        lane_demand("review", 1),
        lane_demand("test", 1),
        lane("build", &["one", "two", "three", "four"], 1, 0),
    ]);
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            pass.set(pass.get() + 1);
            if pass.get() == 3 {
                fs::write(&gauge, r#"[{"usage":{"secondary":{"usedPercent":10}}}]"#).unwrap();
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 4);
    let shared = rig.claude_args("shared");
    let mut expected = [&shared[..], &shared, CODEX_ARGS].repeat(3);
    expected.extend([&shared[..], CODEX_ARGS]);
    assert_eq!(rig.gauge_calls(), expected);
    assert_eq!(
        start_lanes(&api),
        ["build", "build", "build", "review", "test", "build"]
    );
    calls(&api, "/asks", 6);
    let log = text(&runner.stop()).1;
    let notes: Vec<_> = run_lines(&log)
        .filter(|line| line.starts_with("cm run: owner note:"))
        .collect();
    assert_eq!(notes.len(), 1, "{log}");
    for detail in [
        "claude:shared",
        "weekly gauge",
        "codexbar",
        "no number at usage.secondary.usedPercent",
        "retry",
        "No new starts",
        "until the gauge reads again",
        "even with push_through",
    ] {
        assert!(notes[0].contains(detail), "{detail}: {log}");
    }
    let recovered = "cm run: claude:shared weekly gauge reads again";
    assert_eq!(log.matches(recovered).count(), 1, "{log}");
    let passes: Vec<_> = log.split(PASS_LINE).collect();
    assert!(passes[1].contains(notes[0]), "{log}");
    for pass in &passes[1..=3] {
        assert_eq!(pass.matches("worker launched").count(), 1, "{log}");
    }
    let (before_launch, _) = passes[4].split_once("worker launched").unwrap();
    assert!(before_launch.contains(recovered), "{log}");
}

#[test]
fn unread_survives_idle_passes_and_recovers_even_at_the_ceiling() {
    let rig = Rig::new();
    let gauge = rig.path("home/gauge-codex.json");
    let api = rig.basic(vec![lane_demand("build", 1)]);
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            pass.set(pass.get() + 1);
            match pass.get() {
                2 | 7.. => return (200, json!({"lanes": []}).to_string()),
                4 | 5 => {
                    fs::write(&gauge, r#"[{"usage":{"secondary":{"usedPercent":95}}}]"#).unwrap()
                }
                _ => fs::write(&gauge, "bad JSON").unwrap(),
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, DEMAND, 3);
    assert_eq!(rig.status()["unread"], json!(["codex"]));
    calls(&api, DEMAND, 5);
    assert_eq!(rig.status()["unread"], json!([]));
    calls(&api, "/health", 6);
    let log = text(&runner.stop()).1;
    assert!(start_lanes(&api).is_empty());
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS; 8]);
    let announced = |message: &str| {
        log.split(PASS_LINE)
            .enumerate()
            .flat_map(|(pass, output)| output.matches(message).map(move |_| pass))
            .collect::<Vec<_>>()
    };
    assert_eq!(announced("cm run: owner note:"), [1, 6], "{log}");
    assert_eq!(
        announced("cm run: codex weekly gauge reads again"),
        [4],
        "{log}"
    );
}

#[test]
fn changing_stderr_keeps_the_same_unread_gauge_hold() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "codexbar",
        r#"if [ -f "$HOME/gauge-failed-once" ]; then
    echo 'later: weekly service unavailable' >&2
else
    touch "$HOME/gauge-failed-once"
    echo 'first: weekly service unavailable' >&2
    kill -TERM "$$"
fi
exit 1"#,
    );
    let api = rig
        .basic(vec![lane("build", &["one", "two", "three"], 3, 0)])
        .serve();
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    let holds = hold_lines(&stderr, "codex");
    assert_eq!(holds.len(), 1, "{stderr}");
    assert!(
        holds[0].contains("first: weekly service unavailable"),
        "{stderr}"
    );
    let notes: Vec<_> = run_lines(&stderr)
        .filter(|line| line.starts_with("cm run: owner note:"))
        .collect();
    assert_eq!(notes.len(), 1, "{stderr}");
    for detail in [
        "first: weekly service unavailable",
        "signal",
        "later: weekly service unavailable",
    ] {
        assert!(notes[0].contains(detail), "{detail}: {stderr}");
    }

    let previous = requests(&api, "/health").len();
    let restarted = rig.run(&api, "60");
    calls(&api, "/health", previous + 1);
    let log = text(&restarted.stop()).1;
    assert_eq!(log.matches("cm run: owner note:").count(), 1, "{log}");
    assert!(requests(&api, "/starts").is_empty());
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
        rig.settings(&(entry("codex", &reset) + &settings(&rig)));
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
        for detail in [
            reason,
            "stand-in stderr",
            "more stderr",
            "the gauge was not read",
            "no reset is known",
            &reset,
        ] {
            assert!(held[0].contains(detail), "{detail}: {stderr}");
        }
        assert_eq!(rig.gauge_calls(), [CODEX_ARGS; 3]);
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
fn missing_codexbar_holds_instead_of_using_the_entry() {
    let rig = Rig::new();
    fs::remove_file(rig.path("bin/codexbar")).unwrap();
    let until = stamp(wall_seconds() + 7200);
    rig.settings(&(entry("codex", &until) + &settings(&rig)));
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let mut command = rig.cmd(&api);
    // Even a Mac with a real codexbar installed cannot find it here. The loop still needs Git.
    let git = Command::new("which").arg("git").output().unwrap();
    let git = String::from_utf8(git.stdout).unwrap();
    std::os::unix::fs::symlink(git.trim(), rig.path("bin/git")).unwrap();
    command.env("PATH", rig.path("bin"));
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    let held = hold_lines(&stderr, "codex");
    assert_eq!(held.len(), 1, "{stderr}");
    assert!(
        held[0].contains("could not run codexbar") && held[0].contains("the gauge was not read"),
        "{stderr}"
    );
    assert!(start_lanes(&api).is_empty());
}

#[test]
fn deadline_kills_the_gauge_group_preserves_stderr_and_reads_again() {
    let rig = Rig::new();
    let reset = stamp(wall_seconds() + 7200);
    rig.settings(&(entry("codex", &reset) + &settings(&rig)));
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            r#"if [ ! -f "$HOME/gauge-recovered" ]; then
    printf '%s | %s\n' "$*" "${{CLAUDE_CONFIG_DIR:-none}}" >> "$HOME/gauge-calls"
    if [ ! -f "$HOME/first-failure" ]; then
        touch "$HOME/first-failure"
        exit 7
    fi
    echo 'waiting on provider' >&2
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
        "no reset is known",
        "the gauge was not read",
    ] {
        assert!(held[0].contains(detail), "{detail}: {stderr}");
    }
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS; 3]);
    assert_eq!(start_lanes(&api), ["build"]);
}

#[test]
fn an_interrupt_is_observed_between_gauges_and_before_the_first_start() {
    for (provider, expected_calls, failed) in [
        ("codex", 1, false),
        ("claude", 2, false),
        ("codex", 1, true),
    ] {
        let rig = Rig::new();
        rig.profiles(&[("review", "example")]);
        if failed {
            fs::write(rig.path("home/gauge-codex.json"), "[]").unwrap();
        }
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
        let log = text(&runner.finish()).1;
        assert!(!log.contains("owner note:"), "{log}");
        assert_eq!(rig.gauge_calls().len(), expected_calls);
        assert!(start_lanes(&api).is_empty());
        assert!(requests(&api, "/health").is_empty());
    }
}

#[test]
fn a_loop_worker_keeps_its_explicit_lane_when_operator_defaults_differ() {
    let rig = Rig::new();
    let config = rig.path("operator-config");
    create(&config.join("cm"));
    let table = fs::read_to_string(rig.path(LANES)).unwrap();
    assert!(table.contains("adopts = false"));
    fs::write(
        config.join("cm/lanes.toml"),
        table.replace("adopts = false", "adopts = true"),
    )
    .unwrap();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let mut command = rig.cmd(&api);
    command.env("XDG_CONFIG_HOME", config);
    let runner = rig.run_with(command, "60");
    let report = until(|| {
        api.requests()
            .into_iter()
            .find(|req| req.path.ends_with("/asks") || req.path.ends_with("/release"))
    });
    runner.stop();
    assert!(report.path.ends_with("/asks"), "{:?}", report.json());
    let claims = requests(&api, "/claims");
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS]);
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

#[test]
fn one_weekly_hold_survives_gauge_changes_and_read_outages_until_a_worker_starts() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "codexbar",
        r#"
echo read >> "$HOME/gauge-calls"
case $(wc -l < "$HOME/gauge-calls" | tr -d ' ') in
1) echo '[{"usage":{"secondary":{"usedPercent":95,"resetsAt":"2030-01-01T00:00:00Z"}}}]' ;;
2) echo '[{"usage":{"secondary":{"usedPercent":96}}}]' ;;
3) echo '[{"usage":{"secondary":{"usedPercent":97,"resetsAt":"2030-01-08T00:00:00Z"}}}]' ;;
4|5) echo 'unreadable' ;;
6|7) echo 'offline' >&2; exit 7 ;;
8|10) echo '[{"usage":{"secondary":{"usedPercent":10}}}]' ;;
*) echo '[{"usage":{"secondary":{"usedPercent":98}}}]' ;;
esac
"#,
    );
    let mut api = rig.basic(vec![]);
    api.events[0]["at"] = json!(rig.now - 2 * 86400);
    let pass = Cell::new(0);
    let refused = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            pass.set(pass.get() + 1);
        }
        let outage = match pass.get() {
            2 | 3 => Some(DEMAND),
            5 | 6 => Some(EVENTS),
            8 | 9 => Some(BOARD),
            _ => None,
        };
        if outage == Some(&req.path) {
            return (
                503,
                problem("store", &format!("outage {}\ntry again", pass.get())),
            );
        }
        if req.path == DEMAND {
            let cards = if pass.get() == 16 {
                vec![]
            } else {
                vec!["work"]
            };
            return (
                200,
                json!({"lanes": [lane("build", &cards, 1, 0)]}).to_string(),
            );
        }
        if req.path.ends_with("/starts") && !refused.replace(true) {
            return (409, problem("nothing_claimable", "first start refused"));
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 11);
    assert!(requests(&api, "/starts").is_empty());
    calls(&api, "/asks", 1);
    calls(&api, "/health", 17);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build", "build"], "{stderr}");
    assert_eq!(requests(&api, "/claims").len(), 1);
    let holds = hold_lines(&stderr, "codex");
    assert_eq!(holds.len(), 3, "{stderr}");
    let announced: Vec<_> = stderr
        .split(PASS_LINE)
        .enumerate()
        .filter_map(|(pass, output)| output.contains("build held").then_some(pass))
        .collect();
    // Pass 12 was refused, 14 launched a worker, and 16 had no card.
    assert_eq!(announced, [1, 15, 17], "{stderr}");
    // A remembered weekly notice alone cannot suppress stalls during a board
    // outage (8 and 9) or after the gauge clears but the start is refused (12).
    let stalled: Vec<_> = stderr
        .split(PASS_LINE)
        .enumerate()
        .filter_map(|(pass, output)| output.contains("stall filed").then_some(pass))
        .collect();
    assert_eq!(stalled, [8, 9, 12], "{stderr}");
    assert!(holds[0].contains("2030-01-01"), "{stderr}");
    assert!(
        holds[1..].iter().all(|line| line.contains("98% weekly")),
        "{stderr}"
    );
    assert!(stderr.contains("first start refused"), "{stderr}");
    let failures: Vec<_> = run_lines(&stderr)
        .filter(|line| line.contains("Skipping starts"))
        .collect();
    assert_eq!(failures.len(), 3, "{stderr}");
    for (line, name) in failures.iter().zip(["demand", "events", "board"]) {
        assert!(
            line.starts_with(&format!("cm run: {name}:")) && line.contains("try again"),
            "{stderr}"
        );
    }
    assert_eq!(stderr.matches("outage").count(), 3, "{stderr}");
    assert_eq!(stderr.matches(" held (").count(), 3, "{stderr}");
}

// Already past. Only another reading can release a hold.
const SHORT_RESET: &str = "2020-03-01T16:00:00Z";

fn windows(five_hour: Option<u32>, weekly: Option<u32>) -> String {
    let primary = five_hour.map(|used| {
        json!({
            "windowMinutes": 300, "usedPercent": used, "resetsAt": SHORT_RESET
        })
    });
    let secondary = weekly.map(|used| json!({"usedPercent": used}));
    json!([{"usage": {"primary": primary, "secondary": secondary}}]).to_string()
}

#[test]
fn five_hour_hold_resumes_on_a_fresh_read_and_ignores_weekly_push_through() {
    for (weekly, next, push) in [(31, 0, false), (95, 100, true), (95, 0, false)] {
        let rig = Rig::new();
        rig.profiles(&[("review", "example")]);
        if push {
            rig.settings(
                &(entry("claude:example", &stamp(wall_seconds() + 7200)) + &settings(&rig)),
            );
        }
        let config = settings(&rig);
        let path = rig.path("home/gauge-claude:example.json");
        fs::write(&path, windows(Some(100), Some(weekly))).unwrap();
        let mut state = rig.basic(vec![lane_demand("review", 1)]);
        state.events[0]["at"] = json!(rig.now - 2 * 86400);
        let first = Cell::new(true);
        let api = two_passes_with_demand(state, move |req| {
            if req.path == "/health" && first.replace(false) {
                fs::write(&path, windows(Some(next), Some(weekly))).unwrap();
            }
        });
        let runner = rig.run(&api, "1");
        calls(&api, "/health", 2);
        if weekly == 31 {
            calls(&api, "/asks", 1);
        }
        let log = text(&runner.stop()).1;
        let holds: Vec<_> = run_lines(&log)
            .filter(|line| line.contains("review held"))
            .collect();
        assert_eq!(
            holds.len(),
            if weekly == 95 && !push { 2 } else { 1 },
            "{log}"
        );
        logging::has(
            holds[0],
            &[
                "claude:example 5-hour gauge",
                "100% 5-hour",
                SHORT_RESET,
                "ceiling 100%",
            ],
        );
        assert!(!log.contains("pushed through"), "{log}");
        assert!(requests(&api, "/stalls").is_empty(), "{log}");
        assert_eq!(settings(&rig), config);
        assert_eq!(rig.gauge_calls(), vec![rig.claude_args("example"); 2]);
        if weekly == 31 {
            assert_eq!(start_lanes(&api), ["review"], "{log}");
            assert_eq!(
                api.requests()
                    .iter()
                    .take_while(|req| !req.path.ends_with("/starts"))
                    .filter(|req| req.path == DEMAND)
                    .count(),
                2
            );
        } else {
            assert!(start_lanes(&api).is_empty(), "{log}");
            if !push {
                logging::has(holds[1], &["claude:example weekly gauge", "95% weekly"]);
            }
        }
    }
}

#[test]
fn reserves_apply_only_to_the_named_account_and_present_windows() {
    let rig = Rig::new();
    rig.profiles(&[
        ("review", "week"),
        ("test", "short"),
        ("other", "both"),
        ("more", "limited"),
    ]);
    for (profile, five_hour, weekly) in [
        ("week", None, Some(31)),
        ("short", Some(40), None),
        ("both", Some(40), Some(31)),
        ("limited", Some(40), Some(31)),
    ] {
        fs::write(
            rig.path(&format!("home/gauge-claude:{profile}.json")),
            windows(five_hour, weekly),
        )
        .unwrap();
    }
    fs::write(rig.path("home/gauge-codex.json"), windows(Some(100), None)).unwrap();
    let base = settings(&rig);
    for limited in [false, true] {
        if limited {
            rig.settings(&format!(
                r#"{base}
[reserve]
"claude:week" = {{ weekly = 70 }}
"claude:short" = {{ weekly = 100 }}
"claude:both" = {{ five_hour = 59, weekly = 68 }}
"claude:limited" = {{ five_hour = 60, weekly = 68 }}
"#
            ));
        }
        let lanes = ["review", "test", "other", "more", "build"];
        let api = rig
            .basic(
                lanes
                    .iter()
                    .enumerate()
                    .map(|(i, name)| lane(name, &[&format!("card-{i}")], 1, 0))
                    .collect(),
            )
            .serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let expected = if limited {
            &["test", "other"][..]
        } else {
            &lanes[..4]
        };
        calls(&api, "/asks", expected.len());
        let log = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api), expected, "{log}");
        logging::has(&log, &["build held", "codex 5-hour gauge", "100%"]);
        if limited {
            logging::has(&log, &["claude:week weekly gauge", "31%", "ceiling 30%"]);
            logging::has(&log, &["claude:limited 5-hour gauge", "40%", "ceiling 40%"]);
        }
    }
}

#[test]
fn reserve_problems_are_reported_together_with_other_account_settings() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    refuses_all_starts(
        &rig,
        &format!(
            r#"push_through = ['bad']
gauge_override = ['bad']
[reserve]
"claude:example" = {{ five_hour = -1, weekly = 101, daily = 4 }}
"claude:unused" = {{ weekly = 2 }}
codex = {{ five_hour = "0", weekly = nan }}
{}
"#,
            settings(&rig)
        ),
        &[
            "push_through entry 1",
            "gauge_override entry 1",
            "claude:example",
            "five_hour -1",
            "weekly 101",
            "unknown key \"daily\"",
            "no lane in the lane table has account \"claude:unused\"",
            "codex",
            "weekly nan",
            "five_hour \"0\"",
        ],
    );
}

#[test]
fn a_reserve_needs_the_exact_account_name() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    refuses_all_starts(
        &rig,
        &format!(
            "{}\n[reserve]\n'claude:Example' = {{ weekly = 70 }}\n",
            settings(&rig)
        ),
        &["reserve \"claude:Example\": no lane in the lane table has account"],
    );
}

#[test]
fn a_missing_profile_folder_with_a_reserve_stops_only_its_lane() {
    let rig = Rig::new();
    rig.profiles(&[("review", "gone"), ("test", "example")]);
    fs::remove_dir(rig.path("home/.claude-gone")).unwrap();
    rig.gauge("claude:example", 31., None);
    rig.settings(&format!(
        "{}\n[reserve]\n'claude:gone' = {{ weekly = 40 }}\n'claude:example' = {{ weekly = 40 }}\n",
        settings(&rig)
    ));
    let api = rig
        .basic(vec![
            lane("review", &["one"], 1, 0),
            lane("test", &["two"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["test"], "{log}");
    logging::has(&log, &["review held", ".claude-gone"]);
}

#[test]
fn a_five_hour_hold_leaves_its_running_worker_to_finish() {
    check_running_worker(
        &windows(Some(100), Some(31)),
        "5-hour gauge: 100% 5-hour",
        2,
    );
}

#[test]
fn loop_status_uses_the_same_fractional_ceiling_as_starts() {
    let rig = Rig::new();
    fs::write(rig.path("home/gauge-codex.json"), "[]").unwrap();
    let entry = override_entry("codex", 33.4, &stamp(wall_seconds() + 3600));
    rig.settings(&format!(
        "{entry}[reserve]\ncodex = {{weekly = 66.6}}\n{}",
        settings(&rig)
    ));
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&api, "60");
    let status = rig.status();
    let log = text(&runner.stop()).1;
    assert_eq!(status["unread"], json!(["codex"]), "{log}");
    assert!(start_lanes(&api).is_empty(), "{log}");
    logging::has(&log, &["gauge_override 33.4%", "ceiling 33.4%"]);
}

#[test]
fn unread_gauge_override_obeys_the_reserved_weekly_ceiling() {
    let entry = override_entry("claude:example", 31., &stamp(wall_seconds() + 3600));
    let (started, log) = two_claude_passes(
        &format!("{entry}[reserve]\n'claude:example' = {{weekly = 69}}\n"),
        None,
    );
    assert!(started.is_empty(), "{log}");
    logging::has(
        &log,
        &["weekly gauge unread", "gauge_override 31%", "ceiling 31%"],
    );
}

impl Rig {
    /// The Codex `build` lane, and Claude lanes that list their profiles in order.
    pub(super) fn listing(&self, lanes: &[(&str, &[&str])]) {
        let singles: Vec<_> = lanes
            .iter()
            .map(|&(lane, names)| (lane, names[0]))
            .collect();
        self.profiles(&singles);
        let mut settings = default_harnesses() + &self.lane_settings("build", "");
        for (lane, names) in lanes {
            for name in *names {
                create(&self.path(&format!("home/.claude-{name}")));
            }
            settings.push_str(&self.lane_settings(lane, &format!("profiles = {names:?}")));
        }
        self.settings(&settings);
    }

    pub(super) fn reads(&self, profile: &str, answer: &str) {
        let path = self.path(&format!("home/gauge-claude:{profile}.json"));
        fs::write(path, answer).unwrap();
    }

    /// The profile each of the lane's workers ran on, in the order of their starts.
    fn ran_on(&self, api: &StandIn, lane: &str) -> Vec<String> {
        requests(api, &format!("/{lane}/starts"))
            .iter()
            .map(|start| {
                let launch = start.json()["launch"].as_str().unwrap().to_owned();
                let log = self.path(&format!("logs/{lane}/{launch}.log"));
                let log = fs::read_to_string(log).unwrap();
                let (_, dir) = log.split_once("profile=").expect(&log);
                let dir = Path::new(dir.lines().next().unwrap());
                assert_eq!(dir.parent().unwrap(), self.path("home"));
                dir.file_name().unwrap().to_str().unwrap().to_owned()
            })
            .collect()
    }
}

fn launched_on<'a>(log: &'a str, account: &str) -> &'a str {
    logging::has(log, &["worker launched", &format!("account=\"{account}\"")])
}

fn lane_holds<'a>(log: &'a str, lane: &str) -> Vec<&'a str> {
    let said = format!("cm run: {lane} held (");
    run_lines(log)
        .filter(|line| line.starts_with(&said))
        // The event's own fields follow the message.
        .map(|line| line.split(" lane=").next().unwrap())
        .collect()
}

#[test]
fn a_lane_stays_on_its_first_account_while_that_has_room() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    rig.gauge("claude:one", 89.0, None);
    rig.gauge("claude:two", 0.0, None);
    let api = rig.basic(vec![lane_demand("review", 2)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 2);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.ran_on(&api, "review"), [".claude-one"; 2], "{log}");
    assert_eq!(rig.gauge_calls(), [rig.claude_args("one")], "{log}");
}

#[test]
fn a_lane_moves_to_its_second_account_only_while_the_first_is_held() {
    let reserve = "[reserve]\n'claude:one' = { weekly = 70 }\n";
    for (held, entries, reads) in [
        (windows(None, Some(90)), "", 1),
        (windows(Some(100), Some(31)), "", 1),
        (windows(Some(0), Some(31)), reserve, 1),
        ("bad JSON".to_owned(), "", 2),
    ] {
        let rig = Rig::new();
        rig.listing(&[("review", &["one", "two"])]);
        rig.settings(&(settings(&rig) + entries));
        rig.reads("one", &held);
        let gauge = rig.path("home/gauge-claude:one.json");
        let first = Cell::new(true);
        let api = two_passes_with_demand(
            rig.basic(vec![lane("review", &["a", "b"], 1, 0)]),
            move |req| {
                if req.path == "/health" && first.replace(false) {
                    fs::write(&gauge, windows(Some(0), Some(0))).unwrap();
                }
            },
        );
        let runner = rig.run(&api, "1");
        calls(&api, "/asks", 2);
        let log = text(&runner.stop()).1;
        assert_eq!(
            rig.ran_on(&api, "review"),
            [".claude-two", ".claude-one"],
            "{held}: {log}"
        );
        let mut expected = vec![rig.claude_args("one"); reads];
        expected.extend([rig.claude_args("two"), rig.claude_args("one")]);
        assert_eq!(rig.gauge_calls(), expected, "{held}: {log}");
        let passes: Vec<_> = log.split(PASS_LINE).collect();
        launched_on(passes[1], "claude:two");
        launched_on(passes[2], "claude:one");
        assert!(lane_holds(&log, "review").is_empty(), "{held}: {log}");
    }
}

/// The first worker on `profile` is refused by the vendor. Every other one finishes.
pub(super) fn refused_once_on(rig: &Rig, profile: &str) {
    fs::write(rig.path("home/event"), refusals::CLAUDE).unwrap();
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
cat >/dev/null
printf 'profile=%s\n' "$CLAUDE_CONFIG_DIR"
if [ "${{CLAUDE_CONFIG_DIR##*/}}" = '.claude-{profile}' ] && mkdir "$HOME/refused" 2>/dev/null; then
    cat "$HOME/event"
    exit 1
fi
echo '{{"ask":"finished"}}' > .cm/result.json
"#
        ),
    );
}

#[test]
fn a_vendor_refusal_moves_the_lane_until_it_ends() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    refused_once_on(&rig, "one");
    let api = refusals::one_at_a_time(
        rig.basic(vec![lane("review", &["a", "b", "c"], 1, 0)]),
        Api::answer,
    );
    let runner = rig.run(&api, "1");
    calls(&api, "/release", 1);
    calls(&api, "/claim-b/asks", 1);
    let log = text(&runner.stop()).1;
    // The refused account is still read, since a reading can end its refusal.
    let gauges = rig.gauge_calls();
    let second = [rig.claude_args("one"), rig.claude_args("two")];
    assert_eq!(gauges.last(), Some(&second[1]), "{gauges:?}");
    assert!(gauges.windows(2).any(|pair| pair == second), "{gauges:?}");
    launched_on(&log, "claude:one");
    launched_on(&log, "claude:two");
    assert!(lane_holds(&log, "review").is_empty(), "{log}");
    let refused = requests(&api, "/starts")[0].json();
    refusals::age(&rig, refused["launch"].as_str().unwrap(), 1800);
    let runner = rig.run(&api, "60");
    calls(&api, "/claim-c/asks", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(
        rig.ran_on(&api, "review"),
        [".claude-one", ".claude-two", ".claude-one"],
        "{log}"
    );
}

#[test]
fn a_refused_second_account_is_held_beside_the_first_ones_own_reason() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    rig.gauge("claude:one", 95.0, None);
    refused_once_on(&rig, "two");
    let mut state = rig.basic(vec![lane("review", &["a", "b"], 1, 0)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let api = refusals::one_at_a_time(state, Api::answer);
    let runner = rig.run(&api, "1");
    calls(&api, "/release", 1);
    refusals::next_pass(&api);
    refusals::next_pass(&api);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.ran_on(&api, "review"), [".claude-two"], "{log}");
    let holds = lane_holds(&log, "review");
    assert_eq!(
        holds,
        [
            "cm run: review held (claude:one weekly gauge: 95% weekly, codexbar gave no resetsAt, ceiling 90%; \
             claude:two the vendor refused: usage limit)"
        ],
        "{log}"
    );
    let (_, after) = log.split_once("review held").unwrap();
    assert!(!after.contains("stall filed"), "{log}");
}

#[test]
fn a_push_through_spends_only_when_no_listed_account_has_room() {
    for (two, expected, pushed) in [(0.0, ".claude-two", 0), (95.0, ".claude-one", 1)] {
        let rig = Rig::new();
        rig.listing(&[("review", &["one", "two"])]);
        let until = stamp(wall_seconds() + 7200);
        rig.settings(&(entry("claude:one", &until) + &settings(&rig)));
        rig.gauge("claude:one", 99.0, None);
        rig.gauge("claude:two", two, None);
        let api = rig.basic(vec![lane_demand("review", 2)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/asks", 2);
        let log = text(&runner.stop()).1;
        assert_eq!(rig.ran_on(&api, "review"), [expected; 2], "{log}");
        let said = "claude:one pushed through";
        assert_eq!(log.matches(said).count(), pushed, "{log}");
        assert_eq!(
            rig.gauge_calls(),
            [rig.claude_args("one"), rig.claude_args("two")]
        );
        assert!(lane_holds(&log, "review").is_empty(), "{log}");
    }
}

#[test]
fn a_lane_is_held_once_for_all_its_accounts_and_again_when_a_reason_changes() {
    let rig = Rig::new();
    rig.listing(&[
        ("review", &["one", "two"]),
        ("test", &["two", "one"]),
        ("other", &["one", "unread"]),
    ]);
    rig.reads("one", &windows(None, Some(90)));
    rig.reads("two", &windows(Some(100), Some(31)));
    let mut state = rig.basic(vec![
        lane("review", &["a"], 1, 0),
        lane("test", &["full"], 0, 0),
        lane("other", &["also-full"], 0, 0),
    ]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let gauge = rig.path("home/gauge-claude:two.json");
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            pass.set(pass.get() + 1);
            // First only the number changes, then the window.
            let reading = match pass.get() {
                1 => (Some(100), Some(31)),
                2 => (Some(101), Some(32)),
                _ => (Some(0), Some(95)),
            };
            fs::write(&gauge, windows(reading.0, reading.1)).unwrap();
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 4);
    let log = text(&runner.stop()).1;
    assert!(start_lanes(&api).is_empty(), "{log}");
    let one = "claude:one weekly gauge: 90% weekly, codexbar gave no resetsAt, ceiling 90%";
    let two = [
        format!("claude:two 5-hour gauge: 100% 5-hour, reset {SHORT_RESET}, ceiling 100%"),
        "claude:two weekly gauge: 95% weekly, codexbar gave no resetsAt, ceiling 90%".to_owned(),
    ];
    assert_eq!(
        lane_holds(&log, "review"),
        two.each_ref()
            .map(|two| format!("cm run: review held ({one}; {two})")),
        "{log}"
    );
    // An observed hold covers a full lane only once it covers all of that lane's accounts.
    assert_eq!(
        lane_holds(&log, "test"),
        two.each_ref()
            .map(|two| format!("cm run: test held ({two}; {one})")),
        "{log}"
    );
    assert!(lane_holds(&log, "other").is_empty(), "{log}");
    let stalls = requests(&api, "/stalls");
    assert!(
        stalls
            .iter()
            .all(|stall| stall.json()["card"] == "also-full"),
        "{log}"
    );
}

#[test]
fn a_ceiling_after_an_unread_gauge_is_a_new_reason_among_several_accounts() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    rig.reads("one", &windows(None, Some(90)));
    rig.reads("two", "bad JSON");
    let gauge = rig.path("home/gauge-claude:two.json");
    let state = rig.basic(vec![lane("review", &["a"], 1, 0)]);
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            pass.set(pass.get() + 1);
            if pass.get() == 3 {
                fs::write(&gauge, windows(None, Some(95))).unwrap();
            }
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 5);
    let log = text(&runner.stop()).1;
    let holds = lane_holds(&log, "review");
    assert_eq!(holds.len(), 2, "{log}");
    assert!(
        holds[0].contains("claude:two weekly gauge: weekly gauge unread"),
        "{log}"
    );
    assert!(
        holds[1].contains("claude:two weekly gauge: 95% weekly"),
        "{log}"
    );
}

#[test]
fn lanes_with_opposite_orders_keep_their_first_choices_and_share_the_readings() {
    for (one, reviews, tests) in [
        (0.0, ".claude-one", ".claude-two"),
        (95.0, ".claude-two", ".claude-two"),
    ] {
        let rig = Rig::new();
        rig.listing(&[("review", &["one", "two"]), ("test", &["two", "one"])]);
        rig.gauge("claude:one", one, None);
        let api = rig
            .basic(vec![lane_demand("review", 1), lane_demand("test", 1)])
            .serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/asks", 2);
        let log = text(&runner.stop()).1;
        assert_eq!(rig.ran_on(&api, "review"), [reviews], "{log}");
        assert_eq!(rig.ran_on(&api, "test"), [tests], "{log}");
        assert_eq!(
            rig.gauge_calls(),
            [rig.claude_args("one"), rig.claude_args("two")],
            "{log}"
        );
    }
}

#[test]
fn an_account_held_part_way_ends_the_pass_and_the_next_one_picks_again() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    rig.reads("one", "bad JSON");
    let mut state = rig.basic(vec![lane_demand("review", 1)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let (release, held) = mpsc::channel();
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path == EVENTS && first.replace(false) {
            held.recv_timeout(WAIT).unwrap();
        }
        state.answer(req)
    });
    let boundary = wall_seconds() + 5;
    rig.settings(&(override_entry("claude:one", 71.0, &stamp(boundary)) + &settings(&rig)));
    let runner = rig.run(&api, "1");
    calls(&api, EVENTS, 1);
    during_client_setup(&rig, release, || {
        assert!(wall_seconds() < boundary, "client setup came too late");
        until_passes(boundary);
    });
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    let passes: Vec<_> = log.split(PASS_LINE).collect();
    assert!(!passes[1].contains("worker launched"), "{log}");
    launched_on(passes[2], "claude:two");
    assert_eq!(rig.ran_on(&api, "review"), [".claude-two"], "{log}");
    let (one, two) = (rig.claude_args("one"), rig.claude_args("two"));
    // Two failed reads a pass, and the second account only in the second.
    assert_eq!(
        rig.gauge_calls()[..5],
        [&one, &one, &one, &one, &two].map(String::clone)
    );
    assert!(lane_holds(&log, "review").is_empty(), "{log}");
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
}

#[test]
fn a_bad_list_of_profiles_stops_only_its_own_lane() {
    for (keys, details) in [
        ("profiles = []", &["profiles names no Claude profile"][..]),
        (
            "profiles = ['one', 'two', 'one', 'one']",
            &[r#"profiles names "one" twice"#],
        ),
        (
            "profiles = ['one', 'memory', 'a/b', '', 'gone', 'lost', 'one']",
            &[
                r#"refused Claude profile "memory""#,
                r#"refused Claude profile "a/b""#,
                r#"refused Claude profile """#,
                ".claude-gone: ",
                ".claude-lost: ",
                r#"profiles names "one" twice"#,
            ],
        ),
    ] {
        let rig = Rig::new();
        rig.listing(&[("review", &["one"]), ("test", &["two", "one"])]);
        let settings = settings(&rig).replace(r#"profiles = ["one"]"#, keys);
        assert!(settings.contains(keys));
        rig.settings(&settings);
        let api = rig
            .basic(vec![lane_demand("review", 1), lane_demand("test", 1)])
            .serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/asks", 1);
        let log = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api), ["test"], "{keys}: {log}");
        let holds = lane_holds(&log, "review");
        assert_eq!(holds.len(), 1, "{keys}: {log}");
        for detail in details {
            assert!(holds[0].contains(detail), "{detail}: {log}");
        }
        assert!(holds[0].matches("twice").count() <= 1, "{log}");
    }
}

#[test]
fn account_entries_name_any_listed_account_even_on_a_refused_lane() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"]), ("test", &["three", "gone"])]);
    fs::remove_dir(rig.path("home/.claude-gone")).unwrap();
    rig.reads("one", "bad JSON");
    rig.gauge("claude:two", 60.0, None);
    let until = stamp(wall_seconds() + 3600);
    let accepted = format!(
        "push_through = [{{ account = 'claude:gone', until = '{until}' }}]\n{}{}\
         [reserve]\n'claude:two' = {{ weekly = 40 }}\n'claude:three' = {{ weekly = 40 }}\n",
        override_entry("claude:one", 20.0, &until),
        settings(&rig),
    );
    rig.settings(&accepted);
    let api = rig
        .basic(vec![lane_demand("review", 1), lane_demand("test", 1)])
        .serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    // The override stands in for the first account, so the second is not needed.
    assert_eq!(rig.ran_on(&api, "review"), [".claude-one"], "{log}");
    assert_eq!(start_lanes(&api), ["review"], "{log}");
    assert_eq!(rig.gauge_calls(), vec![rig.claude_args("one"); 2], "{log}");
    logging::has(&log, &["test held (fault:", ".claude-gone"]);
    fs::remove_file(rig.path("home/gauge-calls")).unwrap();
    refuses_all_starts(
        &rig,
        &accepted.replace("'claude:three'", "'claude:four'"),
        &["no lane in the lane table has account \"claude:four\""],
    );
}

#[test]
fn signed_out_skips_both_exceptions_until_positive_status_and_switches_only_on_starts() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    let until = stamp(rig.now + 3600);
    rig.settings(&format!(
        "{}{}{}",
        entry("claude:one", &until),
        override_entry("claude:one", 1., &until),
        settings(&rig)
    ));
    tool(
        &rig.path("bin"),
        "claude",
        r#"
test "$*" = "auth status" || exit 2
if test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-one"; then
    cat "$HOME/status"
else
    echo '{"loggedIn":true}'
fi
"#,
    );
    let status = rig.path("home/status");
    let gauge = rig.path("home/gauge-claude:one.json");
    fs::write(&status, r#"{"loggedIn":true}"#).unwrap();
    let pass = Cell::new(0);
    let state = rig.basic(vec![lane("review", &["a", "b", "c", "d"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            pass.set(pass.get() + 1);
            match pass.get() {
                1 => {
                    fs::write(&status, r#"{"loggedIn":false}"#).unwrap();
                    fs::write(&gauge, "unread").unwrap();
                }
                2 => {
                    // A stale low gauge and an inconclusive status cannot clear a sign-out.
                    fs::write(&gauge, windows(None, Some(1))).unwrap();
                    fs::write(&status, "unknown").unwrap();
                }
                3 => fs::write(&status, r#"{"loggedIn":true}"#).unwrap(),
                _ => {}
            }
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 4);
    let log = text(&runner.stop()).1;
    assert_eq!(
        rig.ran_on(&api, "review"),
        [".claude-one", ".claude-two", ".claude-two", ".claude-one"],
        "{log}"
    );
    let one = rig.claude_args("one");
    let two = rig.claude_args("two");
    assert_eq!(
        rig.gauge_calls(),
        [&one, &one, &one, &two, &two, &one].map(String::clone),
        "{log}"
    );
    let host = Command::new("hostname").output().unwrap();
    let note = format!(
        "claude:one signed out on {}. Run CLAUDE_CONFIG_DIR=~/.claude-one claude auth login",
        text(&host).0.trim()
    );
    assert_eq!(owner_notes(&log).len(), 1, "{log}");
    assert!(owner_notes(&log)[0].contains(&note), "{log}");
    assert_eq!(
        log.matches("claude:one signed in again").count(),
        1,
        "{log}"
    );
    assert_eq!(log.matches("switched from").count(), 2, "{log}");
    logging::has(
        &log,
        &[
            "switched from claude:one to claude:two",
            "because claude:one signed out",
        ],
    );
    logging::has(
        &log,
        &["switched from claude:two to claude:one", "comes first"],
    );
    assert!(!log.contains("gauge reads again"), "{log}");
}

#[test]
fn signed_out_survives_restart_and_a_stale_gauge() {
    let rig = Rig::new();
    rig.profiles(&[("review", "one")]);
    let until = stamp(rig.now + 3600);
    rig.settings(&format!(
        "{}{}{}",
        entry("claude:one", &until),
        override_entry("claude:one", 1., &until),
        settings(&rig)
    ));
    rig.reads("one", "unread");
    tool(
        &rig.path("bin"),
        "claude",
        r#"echo '{"loggedIn":false}'; exit 1"#,
    );
    let api = rig.basic(vec![lane_demand("review", 1)]).serve();
    let mut log = String::new();
    for pass in 1..=2 {
        let runner = rig.run(&api, "60");
        calls(&api, "/health", pass);
        log += &text(&runner.stop()).1;
        rig.reads("one", &windows(None, Some(99)));
    }
    assert!(start_lanes(&api).is_empty(), "{log}");
    assert_eq!(rig.gauge_calls().len(), 2, "{log}");
    assert_eq!(log.matches("claude auth login").count(), 1, "{log}");
    assert!(!log.contains("gauge unread"), "{log}");
}

#[test]
fn healthy_login_expiry_prefers_status_and_never_logs_private_fields() {
    let rig = Rig::new();
    rig.profiles(&[
        ("first", "one"),
        ("second", "two"),
        ("third", "three"),
        ("fourth", "four"),
    ]);
    let soon = stamp(rig.now + 3600);
    let later = stamp(rig.now + 4 * 86400);
    tool(
        &rig.path("bin"),
        "claude",
        &format!(
            r#"
echo 'private-status-output' >&2
case "$CLAUDE_CONFIG_DIR" in
    */.claude-one) echo '{{"loggedIn":true,"loginExpiresAt":"{soon}","other":"private-status-output"}}' ;;
    */.claude-two) echo '{{"loggedIn":true,"loginExpiresAt":null}}' ;;
    */.claude-three) echo '{{"loggedIn":true,"loginExpiresAt":"{later}"}}' ;;
    *) echo 'private-status-output' ;;
esac
"#
        ),
    );
    for name in ["one", "two", "three", "four"] {
        let path = rig.path(&format!("home/.claude-{name}/.credentials.json"));
        let file = json!({"claudeAiOauth":{"refreshTokenExpiresAt":(rig.now + 7200)*1000, "other":"private-file-field"}});
        fs::write(
            path,
            if name == "four" {
                "private-file-field".to_string()
            } else {
                file.to_string()
            },
        )
        .unwrap();
    }
    let lanes = ["first", "second", "third", "fourth"]
        .map(|name| lane(name, &[name, &format!("{name}-again")], 1, 0));
    let api = rig.basic(lanes.to_vec()).serve();
    let mut cmd = rig.cmd(&api);
    cmd.env("RUST_LOG", "info,cm::run::login=debug");
    let runner = rig.run_with(cmd, "1");
    calls(&api, "/asks", 8);
    let log = text(&runner.stop()).1;
    assert_eq!(log.matches("login expires at").count(), 2, "{log}");
    for (profile, end) in [("one", soon), ("two", stamp(rig.now + 7200))] {
        logging::has(
            &log,
            &[
                &format!("claude:{profile} login expires at {end}"),
                &format!("CLAUDE_CONFIG_DIR=~/.claude-{profile} claude auth login"),
            ],
        );
    }
    assert!(
        !log.contains("private-status-output") && !log.contains("private-file-field"),
        "{log}"
    );
}

#[test]
fn inconclusive_and_timed_out_status_keep_the_unread_note_without_login_output() {
    let rig = Rig::new();
    rig.profiles(&[("review", "one")]);
    rig.reads("one", "unread");
    tool(
        &rig.path("bin"),
        "claude",
        r#"
echo 'private-status-output' >&2
if mkdir "$HOME/first-status" 2>/dev/null; then
    echo '{"loggedIn":false}'
    exec sleep 60
fi
echo '{"loggedIn":"false"}'
"#,
    );
    let (done, waited) = mpsc::channel();
    let state = rig.basic(vec![lane_demand("review", 1)]);
    let api = two_passes_with_demand(state, move |req| {
        if req.path == "/health" {
            done.send(()).unwrap();
        }
    });
    let began = Instant::now();
    let mut cmd = rig.cmd(&api);
    cmd.env("RUST_LOG", "cm=debug");
    let runner = rig.run_with(cmd, "1");
    waited.recv_timeout(Duration::from_secs(45)).unwrap();
    assert!(began.elapsed() >= Duration::from_secs(30));
    waited.recv_timeout(WAIT).unwrap();
    let log = text(&runner.stop()).1;
    assert_eq!(owner_notes(&log).len(), 1, "{log}");
    assert!(
        owner_notes(&log)[0].contains("failed to read the claude:one weekly gauge twice"),
        "{log}"
    );
    assert_eq!(rig.gauge_calls().len(), 4);
    assert!(start_lanes(&api).is_empty());
    for unwanted in ["private-status-output", "signed out", "claude auth login"] {
        assert!(!log.contains(unwanted), "{log}");
    }
}

#[test]
fn signed_out_holds_reach_watch_despite_overrides_and_clear_on_recovery() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    let until = stamp(rig.now + 3600);
    rig.settings(&(override_entry("claude:one", 1., &until) + &settings(&rig)));
    for profile in ["one", "two"] {
        rig.reads(profile, "unread");
    }
    tool(
        &rig.path("bin"),
        "claude",
        r#"
if test -f "$HOME/recovered"; then echo '{"loggedIn":true}'; else echo '{"loggedIn":false}'; fi"#,
    );
    let state = rig.basic(vec![lane_demand("review", 1)]);
    let recovered = rig.path("home/recovered");
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && recovered.exists() {
            return (200, json!({"lanes":[]}).to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(
        rig.status()["signed_out"],
        json!(["claude:one", "claude:two"]),
        "{log}"
    );
    assert_eq!(rig.status()["unread"], json!([]));
    assert!(start_lanes(&api).is_empty());
    fs::write(rig.path("home/recovered"), "").unwrap();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 2);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.status()["signed_out"], json!([]), "{log}");
    assert_eq!(log.matches("signed in again").count(), 2, "{log}");
}

#[test]
fn idle_and_backup_logins_warn_when_the_known_end_enters_three_days() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "backup"]), ("other", &["two"])]);
    let boundary = wall_seconds() + 4;
    let end = boundary + 3 * 86400;
    let date = stamp(end);
    tool(
        &rig.path("bin"),
        "claude",
        &format!(
            r#"
echo "${{CLAUDE_CONFIG_DIR##*/}}" >> "$HOME/status-calls"
case "$CLAUDE_CONFIG_DIR" in
    */.claude-two) echo '{{"loggedIn":true,"loginExpiresAt":null}}' ;;
    *) echo '{{"loggedIn":true,"loginExpiresAt":"{date}"}}' ;;
esac"#
        ),
    );
    fs::write(
        rig.path("home/.claude-two/.credentials.json"),
        json!({"claudeAiOauth":{"refreshTokenExpiresAt":end*1000}}).to_string(),
    )
    .unwrap();
    let api = rig
        .basic(vec![lane_demand("review", 1), lane_demand("other", 1)])
        .serve();
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 2);
    assert!(wall_seconds() < boundary);
    until_passes(boundary);
    refusals::next_pass(&api);
    refusals::next_pass(&api);
    let log = text(&runner.stop()).1;
    assert_eq!(rig.gauge_calls().len(), 2, "{log}");
    for profile in ["one", "two", "backup"] {
        assert_eq!(
            log.matches(&format!("claude:{profile} login expires at {date}"))
                .count(),
            1,
            "{log}"
        );
    }
    let checks = fs::read_to_string(rig.path("home/status-calls")).unwrap();
    assert_eq!(checks.lines().count(), 6, "{checks}");
}
