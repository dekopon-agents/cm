use super::*;

pub(super) fn has<'a>(log: &'a str, fields: &[&str]) -> &'a str {
    log.lines()
        .find(|line| fields.iter().all(|field| line.contains(field)))
        .unwrap_or_else(|| panic!("missing {fields:?} from:\n{log}"))
}

#[test]
fn two_passes_explain_launches_holds_and_unused_capacity() {
    for filter in [None, Some("cm=debug")] {
        let rig = Rig::new();
        rig.profiles(&[("review", "second")]);
        rig.lane_table(
            &[
                ("build", "codex-exec", "model-a", "high"),
                ("review", "claude-print", "claude-model-b", "low"),
                ("full", "codex-exec", "model-a", "high"),
            ],
            &[],
        );
        rig.settings(
            &[
                default_harnesses(),
                rig.lane_settings("build", ""),
                rig.lane_settings("review", ""),
                rig.lane_settings("full", ""),
                rig.lane_settings("hourly", "ceiling = 1"),
            ]
            .concat(),
        );
        fs::write(rig.path("home/gauge-claude:second.json"), "[]").unwrap();
        let mut api = rig.basic(vec![
            lane("build", &["run-me"], 1, 0),
            lane("review", &["waiting"], 1, 0),
            lane("full", &["later"], 0, 0),
            lane("hourly", &["next"], 1, 0),
            lane("pending", &["already"], 1, 1),
        ]);
        let at = rig.now - 100;
        wasted_start(&mut api.events, "hourly", at, 1);
        let api = api.serve();
        let mut command = rig.cmd(&api);
        if let Some(filter) = filter {
            command.env("RUST_LOG", filter);
        }
        let runner = rig.run_with(command, "1");
        let claims = calls(&api, "/claims", 1);
        calls(&api, "/asks", 1);
        calls(&api, "/health", 2);
        let (stdout, log) = text(&runner.stop());
        let (start, rest) = log.split_once('\n').unwrap();
        let version = format!(" INFO cm run: start, cm {} (", env!("CARGO_PKG_VERSION"));
        assert!(
            start.contains(&version) && start.contains("commit"),
            "{log}"
        );
        assert!(
            rest.lines().all(|line| line.contains(r#"epoch="demo""#)),
            "{log}"
        );
        let claim = claims[0].json();
        let launch = claim["launch"].as_str().unwrap();
        let worker = has(
            &log,
            &[
                " INFO ",
                "agent launched",
                r#"lane="build""#,
                r#"card="run-me""#,
                r#"account="codex""#,
                &format!("launch={launch}"),
                &format!(r#"log_path="logs/build/{launch}.log""#),
            ],
        );
        let pid = worker
            .split_once("pid=")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap();
        assert!(pid.parse::<u32>().unwrap() > 0);
        assert_eq!(stdout.lines().count(), 1);
        assert!(stdout.starts_with(&format!(
            "lane=build launch={launch} card=run-me profile=- clone="
        )));
        has(
            &log,
            &[" INFO ", "token renewed", r#"lane="build""#, "expires_at="],
        );
        has(
            &log,
            &[
                " INFO ",
                "work token minted",
                r#"lane="full""#,
                "expires_at=",
            ],
        );
        assert_eq!(log.matches("token renewed").count(), 4, "{log}");
        has(&log, &[" INFO ", "pass ended", "duration_ms="]);
        assert_eq!(
            log.matches("pass ended").count(),
            log.matches(PASS_LINE).count()
        );
        assert_eq!(log.matches(" held (").count(), 2, "{log}");
        has(
            &log,
            &[
                " INFO ",
                r#"lane="hourly""#,
                &format!(
                    "cm run: hourly held (hourly ceiling 1 for wasted starts, frees by {})",
                    gauges::stamp(at + 3600)
                ),
            ],
        );
        has(
            &log,
            &[
                " INFO ",
                r#"lane="review""#,
                "cm run: review held (claude:second weekly gauge unread)",
            ],
        );
        if filter.is_none() {
            assert!(
                !log.contains(" DEBUG ") && !log.contains("API call"),
                "{log}"
            );
            continue;
        }
        has(
            &log,
            &[
                " DEBUG ",
                "API call",
                "method=GET",
                "/v1/epochs/{epoch}/demand",
                "status=200",
                "duration_ms=",
            ],
        );
        has(
            &log,
            &[
                " DEBUG ",
                "API call",
                "method=POST",
                "/lanes/{lane}/starts",
                "status=200",
                launch,
            ],
        );
        has(&log, &[" DEBUG ", "demand read", "lanes=5"]);
        has(&log, &[" DEBUG ", "events read", "count=4"]);
        has(
            &log,
            &[
                " DEBUG ",
                "lane demand",
                r#"lane="full""#,
                "claimable=1",
                "capacity_left=0",
            ],
        );
        has(&log, &[" DEBUG ", "no room", r#"lane="full""#]);
        has(
            &log,
            &[" DEBUG ", "starts already pending", r#"lane="pending""#],
        );
        has(
            &log,
            &[
                " DEBUG ",
                "quota gauge read",
                "account=codex",
                "used_percent: 0",
            ],
        );
        has(
            &log,
            &[
                " DEBUG ",
                "gauge unread",
                "account=claude:second",
                "no number",
            ],
        );
    }
}

#[test]
fn trace_leaves_the_packet_and_harness_output_in_the_launch_log() {
    let rig = Rig::new();
    rig.settings(&format!(
        "[harnesses]\ncodex-exec = ['harness', 'private-prompt']\n{PRICES}{}",
        rig.lane_settings("build", "")
    ));
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat
echo 'private-card-body' >&2
echo "$1"
printf '{"ask":"finished"}' > .cm/result.json
"#,
    );
    let api = rig.basic(vec![lane("build", &["run-me"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut answer = claimed(req, &api.base);
            answer["packet"] = json!("private-packet\n");
            return (200, answer.to_string());
        }
        api.answer(req)
    });
    let mut command = rig.cmd(&api);
    command.env("RUST_LOG", "trace");
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 1);
    let (stdout, log) = text(&runner.stop());
    has(&log, &[" DEBUG ", "API call"]);
    let claim = requests(&api, "/claims")[0].json();
    let launch = claim["launch"].as_str().unwrap();
    let worker = fs::read_to_string(rig.path(&format!("logs/build/{launch}.log"))).unwrap();
    for marker in ["private-packet", "private-card-body", "private-prompt"] {
        assert!(worker.contains(marker), "{worker}");
        assert!(!log.contains(marker) && !stdout.contains(marker));
    }
    assert!(!worker.contains("API call"));
    assert!(!log.contains("Bearer ") && !log.contains("authorization:"));
}

#[test]
fn module_filters_keep_the_resolved_epoch_and_failed_status() {
    for env in [false, true] {
        let rig = Rig::new();
        let api = rig.basic(vec![]);
        let api = StandIn::start(move |req, _| {
            if req.path == DEMAND {
                return (503, problem("store", "try later"));
            }
            api.answer(req)
        });
        let mut command = rig.without_epoch(&api, Path::new(env!("CARGO_BIN_EXE_cm")));
        command
            .env("RUST_LOG", "cm::api=debug")
            .env_remove("CM_EPOCH");
        if env {
            command.env("CM_EPOCH", "demo");
        } else {
            command.env("XDG_CONFIG_HOME", rig.path("config"));
            create(&rig.path("config/cm"));
            fs::write(rig.path("config/cm/config.toml"), "epoch = 'demo'").unwrap();
        }
        let runner = rig.run_with(command, "60");
        calls(&api, ARCHIVE, 1);
        let log = text(&runner.stop()).1;
        let lines: Vec<_> = log.lines().collect();
        let [cursor, first, retry, second, health, archive, reports @ ..] = lines.as_slice() else {
            panic!("incomplete API log:\n{log}");
        };
        let call = |line: &str, method: &str, route: &str, status: u16| {
            has(
                line,
                &[
                    " DEBUG ",
                    r#"epoch="demo""#,
                    "API call",
                    &format!(" method={method} "),
                    &format!(r#" route="{route}" "#),
                    &format!(" status={status} "),
                    "duration_ms=",
                ],
            );
        };
        call(cursor, "GET", "/v1/epochs/{epoch}/events", 200);
        for line in [first, second] {
            call(line, "GET", "/v1/epochs/{epoch}/demand", 503);
        }
        has(retry, &[" INFO ", r#"epoch="demo""#, "sending again"]);
        call(health, "GET", "/health", 200);
        call(archive, "POST", "/v1/epochs/{epoch}/archive", 200);

        // The interrupt can stop the closing reports after any completed call.
        let closing = [
            ("PUT", "/v1/epochs/{epoch}/loop"),
            ("GET", "/v1/epochs/{epoch}/facts"),
            ("PUT", "/v1/epochs/{epoch}/facts"),
            ("GET", "/v1/epochs/{epoch}/events/wait"),
        ];
        assert!(reports.len() <= closing.len(), "{log}");
        for (line, (method, route)) in reports.iter().zip(closing) {
            call(line, method, route, 200);
        }
    }
}

#[test]
fn once_and_work_ignore_rust_log() {
    let run = |trace| {
        let rig = Rig::new();
        let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
        let invoke = |args: &[&str]| {
            let mut command = rig.cmd(&api);
            if trace {
                command.env("RUST_LOG", "trace");
            }
            let out = command.args(args).output().unwrap();
            assert!(out.status.success(), "{:?}", text(&out));
            (out.stdout, out.stderr)
        };
        let once = invoke(&["run", "--once", "--no-ship"]);
        let work = invoke(&[
            "work",
            "--lane",
            "build",
            "--card",
            "card-1",
            "--launch",
            "launch-1",
            "--worktree",
            "work",
            "--",
            "harness",
            "model-a",
            "high",
        ]);
        (once, work)
    };
    assert_eq!(run(false), run(true));
}

#[test]
fn help_and_readme_show_the_loop_filter() {
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .args(["run", "--help"])
        .output()
        .unwrap();
    let example = "RUST_LOG=cm=debug cm run --loop …";
    assert!(text(&out).0.contains(example), "{:?}", text(&out));
    assert!(include_str!("../../README.md").contains(example));
}

#[test]
fn multiline_diagnostics_stay_on_one_line_and_off_silences_shared_errors() {
    for level in ["info", "off"] {
        let rig = Rig::new();
        let api = rig.basic(vec![lane("build", &["first"], 1, 0)]);
        let api = StandIn::start(move |req, _| {
            if req.path == "/health" || req.path.ends_with("/starts") {
                return (
                    409,
                    problem("nothing_claimable", "changed\r\nwhile starting"),
                );
            }
            api.answer(req)
        });
        let mut command = rig.cmd(&api);
        command.env("RUST_LOG", level);
        let runner = rig.run_with(command, "60");
        calls(&api, "/health", 1);
        let log = text(&runner.stop()).1;
        if level == "off" {
            assert!(log.is_empty(), "{log}");
        } else {
            has(
                &log,
                &[
                    " INFO ",
                    "cm run: starts:",
                    "changed",
                    "while starting",
                    r#"card="first""#,
                ],
            );
            has(
                &log,
                &[" INFO ", "cm run: copy:", "changed", "while starting"],
            );
            assert!(
                !log.contains('\r') && log.lines().all(|line| line.contains(" INFO ")),
                "{log}"
            );
            assert!(!log.contains("agent launched"));
        }
    }
}

fn overdue(rig: &Rig) -> Api {
    let mut api = rig.basic(vec![
        lane("build", &["waiting"], 0, 0),
        lane("review", &["held"], 1, 0),
    ]);
    api.events[0]["at"] = json!(rig.now - 2 * 86400);
    for seq in 2..=4 {
        api.events.push(start_event(seq, "review", rig.now - 601));
    }
    api
}

#[test]
fn filing_errors_keep_the_lane_and_card_once() {
    for stall in ["/build/stalls", "/cards/waiting"] {
        let rig = Rig::new();
        let mut api = overdue(&rig);
        if stall == "/cards/waiting" {
            api.events[0] = claim_event(
                1,
                "build",
                rig.now - 2 * 86400,
                &json!("older"),
                "waiting",
                1,
            );
        }
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/review/faults") || req.path.ends_with(stall) {
                return (503, problem("store", "filing unavailable"));
            }
            api.answer(req)
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let log = text(&runner.stop()).1;
        assert_eq!(requests(&api, stall).len(), 1, "{log}");
        assert_eq!(log.matches("filing unavailable").count(), 2, "{log}");
        has(
            &log,
            &[
                " INFO ",
                r#"epoch="demo""#,
                "cm run: faults:",
                "filing unavailable",
                r#"lane="review""#,
            ],
        );
        has(
            &log,
            &[
                " INFO ",
                r#"epoch="demo""#,
                "cm run: stalls:",
                "filing unavailable",
                r#"lane="build""#,
                r#"card="waiting""#,
            ],
        );
    }
}

#[test]
fn only_new_filed_receipts_announce_a_filing() {
    for repeated in [true, false] {
        let rig = Rig::new();
        let api = overdue(&rig);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/faults") || req.path.ends_with("/stalls") {
                let receipt = if repeated {
                    json!({"kind": "filed", "bug": "existing"})
                } else {
                    json!({"kind": "noted", "card": "waiting"})
                };
                return (
                    200,
                    json!({"repeated": repeated, "receipt": receipt, "opened": []}).to_string(),
                );
            }
            api.answer(req)
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let (stdout, log) = text(&runner.stop());
        assert_eq!(requests(&api, "/faults").len(), 1);
        // Even a replayed fault still holds the lane and exempts it from stalls.
        assert!(requests(&api, "/starts").is_empty());
        assert_eq!(requests(&api, "/stalls").len(), 1);
        assert_eq!(requests(&api, "/stalls")[0].json()["card"], "waiting");
        assert_eq!(
            stdout.matches(&format!("repeated={repeated}")).count(),
            2,
            "{stdout}"
        );
        assert!(
            !log.contains("fault filed") && !log.contains("stall filed"),
            "{log}"
        );
    }
}
