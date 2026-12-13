use super::*;
use time::OffsetDateTime;

const DAY: u64 = 86_400;
const WEEK: u64 = 7 * DAY;
const CODEX_ARGS: &str = "usage --provider codex --json | none";

impl Rig {
    pub(super) fn profiles(&self, profiles: &[(&str, &str)]) {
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
    dated_entry(account, &stamp(wall_seconds() - DAY), Some(until))
}

fn dated_entry(account: &str, from: &str, until: Option<&str>) -> String {
    let end = until.map_or_else(String::new, |until| format!(", until = {until:?}"));
    format!("push_through = [{{ account = {account:?}, from = {from:?}{end} }}]\n")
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
    // Also exercise an until that's a UTC date.
    let tomorrow = stamp(now + DAY)[..10].to_owned();
    let yesterday = stamp(now - DAY)[..10].to_owned();
    for (until, reset, readable, starts) in [
        (&tomorrow, None, true, true),
        (&tomorrow, Some("not a reset time"), true, true),
        (&tomorrow, None, false, true),
        (&yesterday, None, true, false),
        (&yesterday, None, false, false),
    ] {
        if readable {
            rig.gauge("claude:example", 99.0, reset);
        } else {
            rig.weekly_gauge("claude:example", json!({}));
        }
        let config = dated_entry("claude:example", &stamp(now - 2 * DAY), Some(until));
        rig.settings(&(config + &base));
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
            starts,
            "{stderr}"
        );
        let result = if starts { "ends" } else { "ended" };
        assert!(
            stderr.contains(&format!(
                "push_through {result} at the configured end {until}"
            )),
            "{stderr}"
        );
        if let Some(reset) = reset {
            assert!(stderr.contains("invalid resetsAt"), "{reset}: {stderr}");
        }
        if !readable {
            assert!(
                stderr.contains("no number at usage.secondary.usedPercent"),
                "{stderr}"
            );
        }
    }
}

#[test]
fn claude_without_until_gets_seven_days_from_its_start() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    rig.gauge("claude:example", 99.0, None);
    let base = settings(&rig);
    let now = wall_seconds();
    for (age, starts) in [(6 * DAY, true), (7 * DAY, false)] {
        let from = &stamp(now - age)[..10];
        let end = stamp(now - age + WEEK);
        let end = format!("{}T00:00:00Z", &end[..10]);
        rig.settings(&(dated_entry("claude:example", from, None) + &base));
        let api = rig.basic(vec![lane_demand("review", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        if starts {
            calls(&api, "/asks", 1);
        }
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api).len(), usize::from(starts), "{stderr}");
        let result = if starts { "ends" } else { "ended" };
        assert!(
            stderr.contains(&format!(
                "push_through {result} at {end}, seven days after from"
            )),
            "{stderr}"
        );
    }
}

#[test]
fn claude_uses_its_own_end_when_the_next_reading_has_no_reset() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let now = wall_seconds();
    let reset = stamp(now - 1);
    let end = stamp(now + DAY);
    rig.settings(&(entry("claude:example", &end) + &settings(&rig)));
    rig.gauge("claude:example", 99.0, Some(&reset));
    let gauge = rig.path("home/gauge-claude:example.json");
    let updated = json!([{"usage": {"secondary": {"usedPercent": 99}}}]).to_string();
    let first_pass = Cell::new(true);
    let api = two_passes_with_demand(rig.basic(vec![lane_demand("review", 1)]), move |req| {
        if req.path == "/health" && first_pass.replace(false) {
            fs::write(&gauge, &updated).unwrap();
        }
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["review"]);
    let args = rig.claude_args("example");
    assert_eq!(rig.gauge_calls(), [args.as_str(); 2]);
    let held = hold_lines(&stderr, "claude:example");
    assert_eq!(held.len(), 1, "{stderr}");
    assert!(
        held[0].contains(&format!("push_through ended at the weekly reset {reset}")),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("push_through ends at the configured end {end}")),
        "{stderr}"
    );
}

#[test]
fn a_reset_in_an_unusable_reading_can_end_but_cannot_authorize_codex() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let now = wall_seconds();
    let from = stamp(now - DAY);
    rig.settings(&format!(
        "push_through = [{{ account = 'codex', from = '{from}' }}, {{ account = 'claude:example', from = '{from}' }}]\n{}",
        settings(&rig)
    ));
    for failed in [false, true] {
        let (exit, cause) = if failed {
            ("exit 7", "exit status: 7")
        } else {
            ("exit 0", "no number at usage.secondary.usedPercent")
        };
        tool(&rig.path("bin"), "codexbar", &format!("{CODEXBAR}\n{exit}"));
        for (reset, reason) in [
            (now - 1, "ended at the weekly reset"),
            (now + WEEK, "week turned over"),
            (now + DAY, "could not be tied to a week"),
        ] {
            let mut weekly = json!({"resetsAt": stamp(reset)});
            if failed {
                weekly["usedPercent"] = json!(1);
            }
            for account in ["codex", "claude:example"] {
                rig.weekly_gauge(account, weekly.clone());
            }
            let api = rig
                .basic(vec![lane_demand("build", 1), lane_demand("review", 1)])
                .serve();
            let runner = rig.run(&api, "60");
            calls(&api, "/health", 1);
            let active = reset == now + DAY;
            if active {
                calls(&api, "/asks", 1);
            }
            let stderr = text(&runner.stop()).1;
            let held = hold_lines(&stderr, "codex");
            assert_eq!(held.len(), 1, "{stderr}");
            assert!(
                held[0].contains(cause) && held[0].contains(reason),
                "{stderr}"
            );
            if active {
                assert_eq!(start_lanes(&api), ["review"], "{stderr}");
                assert!(
                    stderr.contains(&format!(
                        "push_through ends at the weekly reset {}",
                        stamp(reset)
                    )),
                    "{stderr}"
                );
            } else {
                assert!(start_lanes(&api).is_empty(), "{stderr}");
                let held = hold_lines(&stderr, "claude:example");
                assert_eq!(held.len(), 1, "{stderr}");
                assert!(
                    held[0].contains(cause) && held[0].contains(reason),
                    "{stderr}"
                );
            }
        }
    }
}

#[test]
fn push_through_diagnostics_never_echo_origin_credentials() {
    let rig = Rig::new();
    let marker = "SYNTHETIC_USERINFO";
    let url = format!("https://user:{marker}@example.invalid/repo");
    for entry in [
        "{ account = 'codex', from = 'bad' }".to_owned(),
        format!("{{ account = 'codex', origin = '{url}' }}"),
    ] {
        rig.settings(&format!(
            "push_through = [{entry}]\n{}\n[repositories]\n'a/x' = '{url}'",
            default_harnesses() + &rig.lane_settings("build", "")
        ));
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let (stdout, stderr) = text(&runner.stop());
        assert!(!stdout.contains(marker) && !stderr.contains(marker));
        assert!(
            stderr.contains("push_through entry 1") && stderr.contains("inline credentials"),
            "{stderr}"
        );
        assert!(start_lanes(&api).is_empty());
    }
}

#[test]
fn a_lane_table_error_does_not_silence_entry_faults() {
    let rig = Rig::new();
    fs::write(rig.path("lanes.toml"), "[lanes").unwrap();
    rig.settings("push_through = { account = 'codex', until = 'bad' }");
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    assert_eq!(
        stderr.matches("build held (fault: lanes:").count(),
        1,
        "{stderr}"
    );
    for reason in ["must be an array", "from is required", "until \"bad\""] {
        assert!(stderr.matches(reason).count() >= 2, "{stderr}");
    }
    assert!(!stderr.contains("no lane in the lane table"), "{stderr}");
    assert!(start_lanes(&api).is_empty());
}

#[test]
fn malformed_entries_hold_only_known_accounts_and_explain_every_fault_each_pass() {
    let today = OffsetDateTime::now_utc().date();
    let suggestion =
        format!(r#"{{ account = "codex", from = "{today}", until = "2026-12-14T18:00:00Z" }}"#);
    for (entries, held_entries, details) in [
        (
            r#""codex", { until = true }, { account = 4 }"#,
            0,
            &[
                "entry 1: expected a table",
                "entry 2: account is required",
                "entry 3: account is required",
            ][..],
        ),
        (
            r#"{ account = "codex", until = "2026-12-14T18:00:00Z" }"#,
            1,
            &[r#"entry 1 ("codex"): from is required"#, &suggestion][..],
        ),
        (
            r#"{ account = "codex", from = 2026-12-12, until = 7 }"#,
            1,
            &[
                r#"entry 1 ("codex")"#,
                "from must be a date or RFC 3339 time string",
                "until must be a date or RFC 3339 time string",
                r#"Got { account = "codex", from = 2026-12-12, until = 7 }"#,
            ],
        ),
        (
            r#"{ account = "codex", from = "2026-02-30", until = "not a time", extra = true, other = false }"#,
            1,
            &[
                r#"entry 1 ("codex")"#,
                r#"unknown key "extra""#,
                r#"unknown key "other""#,
                r#"from "2026-02-30" must be a date or RFC 3339 time"#,
                r#"until "not a time" must be a date or RFC 3339 time"#,
            ],
        ),
        (
            r#"{ account = "codex", from = "2026-12-12" }, { account = "codex", from = "2026-12-12", until = "also wrong" }"#,
            2,
            &[
                r#"entry 1 ("codex"): account is named twice"#,
                r#"entry 2 ("codex"): account is named twice"#,
                r#"until "also wrong" must be a date or RFC 3339 time"#,
            ],
        ),
        (
            r#"{ account = "claude:unknown", from = "2026-12-12", extra = true }"#,
            0,
            &[
                r#"entry 1 ("claude:unknown")"#,
                "no lane in the lane table",
                r#"unknown key "extra""#,
            ],
        ),
    ] {
        let expected = if held_entries > 0 {
            &["review", "other"][..]
        } else {
            &["build", "review", "other"][..]
        };
        let from = stamp(wall_seconds() - DAY);
        let push_through = format!(
            "push_through = [{entries}, {{ account = \"claude:example\", from = {from:?} }}]\n"
        );
        assert_entry_isolation(&push_through, 0.0, expected, held_entries, details);
    }
}

#[test]
fn a_nonexistent_leap_second_in_from_holds_only_the_named_account() {
    let now = wall_seconds();
    let from = stamp(now - DAY);
    let until = stamp(now + DAY);
    let push_through = format!(
        r#"push_through = [
  {{ account = "claude:example", from = "2026-11-30T23:59:60Z", until = "{until}" }},
  {{ account = "codex", from = "{from}" }},
]
"#
    );
    assert_entry_isolation(
        &push_through,
        99.0,
        &["build", "other"],
        1,
        &[
            r#"from "2026-11-30T23:59:60Z" must be a date or RFC 3339 time: no leap second at this UTC time"#,
        ],
    );
}

#[test]
fn a_nonexistent_leap_second_in_until_holds_only_the_named_account() {
    let from = stamp(wall_seconds() - DAY);
    let push_through = format!(
        r#"push_through = [
  {{ account = "codex", from = "{from}", until = "2026-11-30T18:59:60-05:00" }},
  {{ account = "claude:example", from = "{from}" }},
]
"#
    );
    assert_entry_isolation(
        &push_through,
        0.0,
        &["review", "other"],
        1,
        &[
            r#"until "2026-11-30T18:59:60-05:00" must be a date or RFC 3339 time: no leap second at this UTC time"#,
        ],
    );
}

#[test]
fn a_datetime_marker_key_cannot_hide_a_duplicate_account() {
    let from = stamp(wall_seconds() - DAY);
    let push_through = format!(
        r#"push_through = [
  {{ account = "claude:example", "$__toml_private_datetime" = "2026-12-12" }},
  {{ account = "claude:example", from = "{from}" }},
  {{ account = "codex", from = "{from}" }},
]
"#
    );
    assert_entry_isolation(
        &push_through,
        99.0,
        &["build", "other"],
        2,
        &[
            r#"entry 1 ("claude:example"): unknown key "$__toml_private_datetime""#,
            r#"entry 2 ("claude:example"): account is named twice"#,
            "account is named twice. from is required",
            r#"Got { "$__toml_private_datetime" = "2026-12-12", account = "claude:example" }"#,
        ],
    );
}

#[test]
fn an_invalid_datetime_marker_key_holds_only_its_account() {
    let from = stamp(wall_seconds() - DAY);
    let push_through = format!(
        r#"push_through = [
  {{ account = "codex", from = "{from}", "$__toml_private_datetime" = "oops" }},
  {{ account = "claude:example", from = "{from}" }},
]
"#
    );
    assert_entry_isolation(
        &push_through,
        0.0,
        &["review", "other"],
        1,
        &[r#"entry 1 ("codex"): unknown key "$__toml_private_datetime""#],
    );
}

#[test]
fn a_datetime_marker_key_inside_until_holds_only_its_account() {
    let from = stamp(wall_seconds() - DAY);
    let push_through = format!(
        r#"[[push_through]]
account = "codex"
from = "{from}"
[push_through.until]
"$__toml_private_datetime" = false

[[push_through]]
account = "claude:example"
from = "{from}"
"#
    );
    assert_entry_isolation(
        &push_through,
        0.0,
        &["review", "other"],
        1,
        &[
            r#"entry 1 ("codex"): until must be a date or RFC 3339 time string"#,
            r#"until = { "$__toml_private_datetime" = false }"#,
        ],
    );
}

fn assert_entry_isolation(
    push_through: &str,
    codex_usage: f64,
    expected_lanes: &[&str],
    held_entries: usize,
    details: &[&str],
) {
    let rig = Rig::new();
    rig.profiles(&[("review", "example"), ("other", "unlisted")]);
    let reset = stamp(wall_seconds() + DAY);
    rig.gauge("codex", codex_usage, Some(&reset));
    rig.gauge("claude:example", 99.0, None);
    rig.settings(&format!("{push_through}{}", settings(&rig)));
    let (release, blocked) = mpsc::channel();
    let checks = Cell::new(0);
    let api = two_passes_with_demand(
        rig.basic(vec![
            lane("build", &["build-1", "build-2"], 1, 0),
            lane("review", &["review-1", "review-2"], 1, 0),
            lane("other", &["other-1", "other-2"], 1, 0),
        ]),
        move |req| {
            if req.path == "/health" {
                let pass = checks.get() + 1;
                checks.set(pass);
                if pass == 2 {
                    blocked.recv_timeout(WAIT).unwrap();
                }
            }
        },
    );
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    runner.interrupt();
    release.send(()).unwrap();
    let stderr = text(&runner.finish()).1;
    let expected = expected_lanes.repeat(2);
    assert_eq!(start_lanes(&api), expected, "{stderr}");
    calls(&api, "/asks", expected.len());
    for detail in details {
        assert_eq!(stderr.matches(detail).count(), 2, "{detail}: {stderr}");
    }
    assert_eq!(
        stderr.matches("Starts held for this account").count(),
        2 * held_entries,
        "{stderr}"
    );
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
    let stalls: Vec<_> = requests(&api, "/stalls")
        .iter()
        .map(|req| req.json()["card"].clone())
        .collect();
    assert_eq!(stalls, ["build-2", "second-1", "build-2", "second-1"]);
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
    for (offset, next_reason) in [
        (0, "ended at the configured end"),
        (2 * DAY, "the week turned over"),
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
        calls(&api, "/starts", 1);
        assert!(
            wall_seconds() < reset,
            "the first-week start must be sent before the reset"
        );
        calls(&api, DEMAND, 2);
        // The stand-in has already generated the first pass from the old gauge.
        assert_eq!(start_lanes(&api).len(), 1);
        until_passes(reset);
        rig.gauge("codex", 99.0, Some(&next_reset));
        release.send(()).unwrap();
        calls(&api, "/health", 2);
        calls(&api, "/asks", 1);
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api).len(), 1);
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
        assert!(
            lines[0].contains(next_reason) && lines[0].contains(&next_reset),
            "{stderr}"
        );
        assert_eq!(
            stderr.matches("codex pushed through").count(),
            1,
            "{stderr}"
        );
    }
}

#[test]
fn unchanged_codex_line_holds_after_reset_in_the_same_runner_and_after_restart() {
    let rig = Rig::new();
    let now = wall_seconds();
    let reset = now + 5;
    let reset_text = stamp(reset);
    let next_reset = stamp(reset + WEEK);
    let replacement_reset = stamp(now + DAY);
    let from = &stamp(now - DAY)[..10];
    let config = dated_entry("codex", from, Some(&stamp(now + 2 * DAY))) + &settings(&rig);
    rig.settings(&config);
    rig.gauge("codex", 99.0, Some(&reset_text));
    let failed = rig.path("home/fail-gauge");
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!("( {CODEXBAR}\n)\n[ ! -f \"$HOME/fail-gauge\" ] || exit 7"),
    );

    let api = rig.basic(vec![lane(
        "build",
        &["build-1", "build-2", "build-3"],
        2,
        0,
    )]);
    let (release, blocked) = mpsc::channel();
    let passes = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let pass = passes.get() + 1;
            passes.set(pass);
            match pass {
                2..=7 => blocked.recv_timeout(WAIT).unwrap(),
                8.. => return (200, json!({"lanes": []}).to_string()),
                _ => {}
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/starts", 2);
    assert!(
        wall_seconds() < reset,
        "both first-week starts must precede the reset"
    );
    until_passes(reset);

    let cases = [
        (
            json!({"usedPercent": 99, "resetsAt": reset_text}),
            format!("push_through ended at the weekly reset {reset_text}"),
        ),
        (
            json!({"usedPercent": 99, "resetsAt": next_reset}),
            format!("the week turned over since from (the week began at {reset_text})"),
        ),
        (
            json!({"usedPercent": 99}),
            "could not be tied to a week (codexbar gave no resetsAt)".to_owned(),
        ),
        (
            json!({"usedPercent": 99, "resetsAt": "not a time"}),
            "could not be tied to a week (invalid resetsAt".to_owned(),
        ),
        (
            json!({"resetsAt": replacement_reset}),
            "no number at usage.secondary.usedPercent".to_owned(),
        ),
        (
            json!({"usedPercent": 99, "resetsAt": replacement_reset}),
            "exit status: 7".to_owned(),
        ),
    ];
    for (index, (weekly, reason)) in cases.iter().enumerate() {
        let pass = index + 2;
        calls(&api, DEMAND, pass);
        rig.weekly_gauge("codex", weekly.clone());
        if index == cases.len() - 1 {
            fs::write(&failed, "").unwrap();
        }
        release.send(()).unwrap();
        calls(&api, "/health", pass);
        assert_eq!(start_lanes(&api), ["build", "build"], "{reason}");

        let restarted = rig.basic(vec![lane_demand("build", 1)]).serve();
        let fresh = rig.run(&restarted, "60");
        calls(&restarted, "/health", 1);
        let stderr = text(&fresh.stop()).1;
        assert!(start_lanes(&restarted).is_empty(), "{stderr}");
        let held = hold_lines(&stderr, "codex");
        assert_eq!(held.len(), 1, "{stderr}");
        assert!(held[0].contains(reason), "{stderr}");
        if index >= 2 {
            assert!(held[0].contains("could not be tied to a week"), "{stderr}");
        }
    }
    calls(&api, "/asks", 2);
    let stderr = text(&runner.stop()).1;
    let held = hold_lines(&stderr, "codex");
    // The reset passed, the week turned over, then the entry could not be tied
    // to a week. Further errors change the wording of that last refusal only.
    assert_eq!(held.len(), 3, "{stderr}");
    for (line, (_, reason)) in held.iter().zip(&cases) {
        assert!(line.contains(reason), "{stderr}");
    }
    assert_eq!(start_lanes(&api), ["build", "build"]);
    assert_eq!(
        stderr.matches("codex pushed through").count(),
        1,
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "push_through ends at the weekly reset {reset_text}"
        )),
        "{stderr}"
    );
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS; 1 + 2 * 6]);
    assert_eq!(settings(&rig), config);
}

#[test]
fn a_future_line_holds_at_the_ceiling_and_allows_ordinary_starts_below_it() {
    let rig = Rig::new();
    let now = wall_seconds();
    let from = stamp(now + DAY);
    let active = stamp(now - DAY);
    let base = settings(&rig);
    let reset = stamp(now + 2 * DAY);
    for (line_start, used, reported_reset, starts) in [
        (&from, 99.0, Some(reset.as_str()), false),
        (&from, 94.0, Some(reset.as_str()), true),
        (&active, 94.0, None, true),
        (&active, 94.0, Some("not a time"), true),
    ] {
        rig.settings(&(dated_entry("codex", line_start, None) + &base));
        rig.gauge("codex", used, reported_reset);
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        if starts {
            calls(&api, "/asks", 1);
        }
        let stderr = text(&runner.stop()).1;
        assert_eq!(start_lanes(&api).len(), usize::from(starts), "{stderr}");
        assert!(!stderr.contains("pushed through"), "{stderr}");
        if !starts {
            assert!(
                stderr.contains(&format!("push_through has not begun (from {from})")),
                "{stderr}"
            );
        }
    }
}

#[test]
fn an_account_held_before_from_can_start_later_in_the_same_pass() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("review", "claude-print", "model-b", "low"),
        ("second", "codex-exec", "model-a", "high"),
    ]);
    create(&rig.path("home/.claude-example"));
    let from = wall_seconds() + 5;
    let config = dated_entry("codex", &stamp(from), None)
        + &default_harnesses()
        + &rig.lane_settings("build", "")
        + &rig.lane_settings("review", r#"profile = "example""#)
        + &rig.lane_settings("second", "");
    rig.settings(&config);
    rig.gauge("codex", 99.0, Some(&stamp(from + DAY)));
    let (release, blocked) = mpsc::channel();
    let api = rig.basic(vec![
        lane_demand("build", 1),
        lane_demand("review", 1),
        // Capacity leaves a card waiting after the entry opens. Only
        // the first lane was held before from.
        lane("second", &["second-1", "second-2"], 1, 0),
    ]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/review/starts") {
            blocked.recv_timeout(WAIT).unwrap();
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/review/starts", 1);
    assert!(
        wall_seconds() < from,
        "the first Codex opportunity must precede from"
    );
    until_passes(from);
    release.send(()).unwrap();
    calls(&api, "/health", 1);
    calls(&api, "/asks", 2);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["review", "second"]);
    let holds = hold_lines(&stderr, "codex");
    assert_eq!(holds.len(), 1, "{stderr}");
    assert!(holds[0].contains("build held"), "{stderr}");
    assert!(stderr.contains("push_through has not begun"), "{stderr}");
    assert_eq!(
        stderr.matches("codex pushed through").count(),
        1,
        "{stderr}"
    );
    assert_eq!(
        rig.gauge_calls(),
        [CODEX_ARGS.to_owned(), rig.claude_args("example")]
    );
}

#[test]
fn comment_saves_and_file_times_do_not_change_dated_decisions() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example"), ("expired", "expired")]);
    let now = wall_seconds();
    let live = stamp(now - DAY);
    let expired = stamp(now - 8 * DAY);
    rig.settings(&format!(
        "push_through = [{{ account = \"claude:example\", from = {live:?} }}, {{ account = \"claude:expired\", from = {expired:?} }}]\n{}",
        settings(&rig)
    ));
    rig.gauge("claude:example", 99.0, None);
    rig.gauge("claude:expired", 99.0, None);
    let path = rig.path("settings.toml");
    let old = UNIX_EPOCH + Duration::from_secs(now - 30 * DAY);
    fs::File::open(&path).unwrap().set_modified(old).unwrap();
    let api = rig.basic(vec![
        lane("review", &["review-1", "review-2", "review-3"], 1, 0),
        lane_demand("expired", 1),
    ]);
    let commented = settings(&rig) + "\n# same entries\n";
    let checks = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            let pass = checks.get() + 1;
            checks.set(pass);
            if pass == 1 {
                fs::write(&path, &commented).unwrap();
                fs::File::open(&path).unwrap().set_modified(old).unwrap();
            }
            if pass == 2 {
                let new = UNIX_EPOCH + Duration::from_secs(now + DAY);
                fs::File::open(&path).unwrap().set_modified(new).unwrap();
            }
        }
        if req.path == DEMAND && checks.get() >= 3 {
            return (200, json!({"lanes": []}).to_string());
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 3);
    calls(&api, "/asks", 3);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["review"; 3]);
    assert_eq!(
        stderr.matches("claude:example pushed through").count(),
        3,
        "{stderr}"
    );
    let holds = hold_lines(&stderr, "claude:expired");
    assert_eq!(holds.len(), 1, "{stderr}");
    let end = stamp(now - DAY);
    assert!(holds.iter().all(|line| line.contains(&end)), "{stderr}");
}

#[test]
fn two_runners_share_settings_without_writing_beside_them() {
    let rig = Rig::new();
    let reset = stamp(wall_seconds() + DAY);
    rig.gauge("codex", 99.0, Some(&reset));
    let config = entry("codex", &reset) + &settings(&rig);
    rig.settings(&config);
    for path in ["trees", "logs", "state"] {
        create(&rig.path(path));
    }
    let files = || {
        fs::read_dir(rig.dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<BTreeSet<_>>()
    };
    let initial = files();
    let paused_at_demand = || {
        let api = rig.basic(vec![lane_demand("build", 1)]);
        let (release, blocked) = mpsc::channel();
        let api = StandIn::start(move |req, _| {
            if req.path == DEMAND {
                blocked.recv_timeout(WAIT).unwrap();
            }
            api.answer(req)
        });
        (api, release)
    };

    let (first, release_first) = paused_at_demand();
    let one = rig.run(&first, "60");
    calls(&first, DEMAND, 1);
    let (second, release_second) = paused_at_demand();
    let two = rig.run(&second, "60");
    calls(&second, DEMAND, 1);
    release_first.send(()).unwrap();
    release_second.send(()).unwrap();
    for (mut runner, api, crash) in [(one, first, true), (two, second, false)] {
        calls(&api, "/health", 1);
        calls(&api, "/asks", 1);
        let out = if crash {
            runner.0.as_mut().unwrap().kill().unwrap();
            let out = runner.output();
            assert!(!out.status.success());
            out
        } else {
            runner.stop()
        };
        let stderr = text(&out).1;
        assert_eq!(start_lanes(&api), ["build"]);
        assert_eq!(
            stderr.matches("codex pushed through").count(),
            1,
            "{stderr}"
        );
        assert_eq!(files(), initial);
    }
    assert_eq!(rig.gauge_calls(), [CODEX_ARGS; 2]);
    assert_eq!(settings(&rig), config);

    let restarted = rig.basic(vec![lane_demand("build", 1)]).serve();
    let runner = rig.run(&restarted, "60");
    calls(&restarted, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&restarted), ["build"]);
    assert_eq!(
        stderr.matches("codex pushed through").count(),
        1,
        "{stderr}"
    );
    assert_eq!(files(), initial);
}

#[test]
fn deleting_the_entry_between_passes_withdraws_the_override() {
    let rig = Rig::new();
    let base = settings(&rig);
    rig.settings(&(entry("codex", &stamp(wall_seconds() + 86_400)) + &base));
    rig.gauge("codex", 99.0, Some(&stamp(wall_seconds() + 7200)));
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
fn a_refused_entry_changes_an_existing_weekly_hold_once() {
    let rig = Rig::new();
    let now = wall_seconds();
    let base = settings(&rig);
    let path = rig.path("settings.toml");
    let future = dated_entry("codex", &stamp(now + DAY), None);
    let edited = dated_entry("codex", &stamp(now + DAY), Some(&stamp(now + 2 * DAY)));
    let expired = dated_entry("codex", &stamp(now - 8 * DAY), None);
    let active = dated_entry("codex", &stamp(now - DAY), None);
    rig.gauge("codex", 99.0, None);
    let api = rig.basic(vec![lane_demand("build", 1)]);
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            pass.set(pass.get() + 1);
            // Change the file between passes without restarting the loop.
            let line = match pass.get() {
                1 | 2 => &future,
                3 => &edited,
                4 | 6 => &expired,
                5 => "push_through = [{ account = 'codex' }]\n",
                7 | 8 => &active,
                _ => "",
            };
            fs::write(&path, format!("{line}{base}")).unwrap();
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 10);
    let stderr = text(&runner.stop()).1;
    assert!(start_lanes(&api).is_empty(), "{stderr}");
    let holds = hold_lines(&stderr, "codex");
    assert_eq!(holds.len(), 7, "{stderr}");
    assert!(!holds[0].contains("push_through"), "{stderr}");
    assert!(
        holds[1..3]
            .iter()
            .all(|line| line.contains("has not begun")),
        "{stderr}"
    );
    assert!(
        holds[3..5]
            .iter()
            .all(|line| line.contains("seven days after from")),
        "{stderr}"
    );
    assert!(holds[5].contains("could not be tied to a week"), "{stderr}");
    assert!(!holds[6].contains("push_through"), "{stderr}");
}

#[test]
fn a_push_through_with_a_refused_start_clears_the_previous_weekly_hold() {
    let rig = Rig::new();
    let now = wall_seconds();
    let active = dated_entry("codex", &stamp(now - DAY), None);
    rig.settings(&(active + &settings(&rig)));
    rig.gauge("codex", 99.0, None);
    let gauge = rig.path("home/gauge-codex.json");
    let api = rig.basic(vec![lane_demand("build", 1)]);
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            pass.set(pass.get() + 1);
            // Only the second pass has a usable reset.
            let reset = (pass.get() == 1).then(|| stamp(now + DAY));
            let weekly = json!({"usedPercent": 99, "resetsAt": reset});
            fs::write(&gauge, json!([{"usage":{"secondary":weekly}}]).to_string()).unwrap();
        }
        if req.path.ends_with("/starts") {
            return (409, problem("nothing_claimable", "start refused"));
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 4);
    let stderr = text(&runner.stop()).1;
    assert_eq!(start_lanes(&api), ["build"], "{stderr}");
    assert!(requests(&api, "/claims").is_empty());
    assert_eq!(
        stderr.matches("codex pushed through").count(),
        1,
        "{stderr}"
    );
    assert_eq!(
        stderr.matches("could not be tied to a week").count(),
        2,
        "{stderr}"
    );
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
fn an_observed_weekly_hold_includes_full_lanes_and_respects_lane_faults() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("other", "codex-exec", "model-a", "high"),
        ("paused", "codex-exec", "model-a", "high"),
        ("pending", "codex-exec", "model-a", "high"),
    ]);
    rig.gauge("codex", 98.0, None);
    let api = rig.basic(vec![
        lane("build", &["full"], 0, 0),
        lane("other", &["ready"], 1, 0),
        lane("paused", &["fault"], 0, 0),
        lane("pending", &["in-flight"], 1, 1),
    ]);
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
        for detail in [
            reason,
            "stand-in stderr",
            "more stderr",
            "weekly gauge unread",
            "could not be tied to a week",
            &reset,
        ] {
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
fn missing_codexbar_holds_instead_of_using_the_entry() {
    let rig = Rig::new();
    fs::remove_file(rig.path("bin/codexbar")).unwrap();
    let until = stamp(wall_seconds() + 7200);
    rig.settings(&(entry("codex", &until) + &settings(&rig)));
    let api = rig.basic(vec![lane_demand("build", 1)]).serve();
    let mut command = rig.cmd(&api);
    // Even a Mac with a real codexbar installed cannot find it here.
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
fn unreadable_gauge_holds_codex_with_or_without_a_line() {
    let rig = Rig::new();
    let base = settings(&rig);
    let until = stamp(wall_seconds() + 86_400);
    tool(&rig.path("bin"), "codexbar", "printf 'not JSON'");
    for (config, has_entry) in [
        (base.clone(), false),
        (entry("codex", &until) + &base, true),
    ] {
        rig.settings(&config);
        let api = rig.basic(vec![lane_demand("build", 1)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let stderr = text(&runner.stop()).1;
        assert!(start_lanes(&api).is_empty(), "{stderr}");
        assert_eq!(hold_lines(&stderr, "codex").len(), 1, "{stderr}");
        assert!(!stderr.contains("codex pushed through"), "{stderr}");
        assert_eq!(
            stderr.contains("could not be tied to a week"),
            has_entry,
            "{stderr}"
        );
        assert!(stderr.contains("invalid codexbar JSON"), "{stderr}");
    }
}

#[test]
fn a_timed_out_gauge_can_end_a_claude_entry() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    let now = wall_seconds();
    let reset = stamp(now - 1);
    rig.settings(&(dated_entry("claude:example", &stamp(now - DAY), None) + &settings(&rig)));
    rig.gauge("claude:example", 1.0, Some(&reset));
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!("{CODEXBAR}\nexec 1>&-\nexec sleep 60"),
    );
    let api = rig.basic(vec![lane_demand("review", 1)]);
    let (done, waited) = mpsc::channel();
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            done.send(()).unwrap();
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    waited.recv_timeout(Duration::from_secs(45)).unwrap();
    let stderr = text(&runner.stop()).1;
    assert!(start_lanes(&api).is_empty(), "{stderr}");
    let held = hold_lines(&stderr, "claude:example");
    assert_eq!(held.len(), 1, "{stderr}");
    assert!(held[0].contains("30-second deadline"), "{stderr}");
    assert!(
        held[0].contains(&format!("ended at the weekly reset {reset}")),
        "{stderr}"
    );
}

#[test]
fn deadline_kills_the_gauge_group_preserves_stderr_and_reads_again() {
    let rig = Rig::new();
    let reset = wall_seconds() - 1;
    let reset_text = stamp(reset);
    let config = dated_entry("codex", &stamp(reset - 3_600), None);
    rig.settings(&(config + &settings(&rig)));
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
        "push_through ended at the weekly reset",
        &reset_text,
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
fn a_loop_worker_keeps_its_explicit_lane_when_operator_defaults_differ() {
    let rig = Rig::new();
    let config = rig.path("operator-config");
    create(&config.join("cm"));
    let table = fs::read_to_string(rig.path("lanes.toml")).unwrap();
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
4) echo 'unreadable' ;;
5) echo 'offline' >&2; exit 7 ;;
6|8) echo '[{"usage":{"secondary":{"usedPercent":10}}}]' ;;
*) echo '[{"usage":{"secondary":{"usedPercent":98}}}]' ;;
esac
"#,
    );
    let api = rig.basic(vec![]);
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
    assert!(holds[0].contains("2030-01-01"), "{stderr}");
    assert!(
        holds[1..].iter().all(|line| line.contains("98% weekly")),
        "{stderr}"
    );
    assert!(stderr.contains("first start refused"), "{stderr}");
    let failures: Vec<_> = stderr
        .lines()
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
