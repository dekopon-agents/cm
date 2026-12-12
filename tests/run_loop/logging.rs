use super::*;

const PACKET: &str = "PRIVATE_PACKET_BODY_7C2";
const CARD_BODY: &str = "PRIVATE_CARD_BODY_6A1";
const GAUGE_STDERR: &str = "PRIVATE_GAUGE_STDERR_9E0";
const GAUGE_JSON: &str = "PRIVATE_GAUGE_JSON_524";
const PROMPT: &str = "PRIVATE_HARNESS_PROMPT_B94";

fn has<'a>(log: &'a str, fields: &[&str]) -> &'a str {
    log.lines()
        .find(|line| fields.iter().all(|field| line.contains(field)))
        .unwrap_or_else(|| panic!("missing {fields:?} from:\n{log}"))
}

fn stand_in(rig: &Rig) -> StandIn {
    let mut api = rig.basic(vec![
        lane("build", &["run-me"], 1, 0),
        lane("hourly", &["wait-for-hour"], 2, 0),
        lane("review", &["wait-for-gauge"], 2, 0),
        lane("refused", &["unclaimable"], 2, 0),
        lane("paused", &["wait-for-remedy"], 0, 0),
        lane("resumed", &["wait-for-capacity"], 0, 0),
    ]);
    for (index, age) in [3_450, 3_540, 3_480, 70, 71, 72, 73]
        .into_iter()
        .enumerate()
    {
        api.events
            .push(start_event(index as u64 + 2, "hourly", rig.now - age));
    }
    for (seq, lane) in [(9, "paused"), (10, "resumed")] {
        api.events.push(json!({
            "seq": seq, "at": rig.now, "actor": "run", "verb": "file",
            "event": {"verb": "file", "reason": CARD_BODY, "filing": {"kind": "fault", "lane": lane}}
        }));
    }
    StandIn::start(move |req, _| match req.path.as_str() {
        "/v1/epochs/demo/lanes/refused/starts" => (
            409,
            problem("nothing_claimable", &format!("{CARD_BODY}\n{PACKET}")),
        ),
        "/v1/epochs/demo/lanes/build/claims" => {
            let mut reply = claimed(req, &api.base);
            reply["packet"] = json!(format!("{PACKET}\n"));
            (200, reply.to_string())
        }
        "/v1/epochs/demo/board" => {
            let counts = json!({"input_tokens": 0, "cached_input_tokens": 0,
                "output_tokens": 0, "unknown": 0});
            (
                200,
                json!({"cards": [], "lanes": [
                {"lane": "paused", "paused": true},
                {"lane": "resumed", "paused": false},
            ], "costs": {"work": counts, "gate": counts, "preflight": counts,
                "triage": counts, "waste": counts}, "forces": 0, "preflight_rejections": 0})
                .to_string(),
            )
        }
        _ => api.answer(req),
    })
}

#[test]
fn one_loop_pass_explains_starts_and_holds_at_the_selected_level() {
    for filter in [
        None,
        Some("cm=info"),
        Some("cm=debug"),
        Some("trace"),
        Some("off"),
    ] {
        let rig = Rig::new();
        rig.lane_table(
            &[
                ("build", "codex-exec", "model-a", "high"),
                ("hourly", "codex-exec", "model-a", "high"),
                ("review", "claude-print", "model-b", "low"),
                ("refused", "codex-exec", "model-a", "high"),
            ],
            &[],
        );
        create(&rig.path("home/.claude-review"));
        rig.settings(&[
            format!("[harnesses]\ncodex-exec = [\"codex\", \"exec\", \"--json\", \"--model\", \"{{model}}\", \"-\", {PROMPT:?}]\nclaude-print = [\"harness\"]\n"),
            rig.lane_settings("build", ""),
            rig.lane_settings("hourly", ""),
            rig.lane_settings("review", r#"profile = "review""#),
            rig.lane_settings("refused", ""),
        ].concat());
        tool(&rig.path("bin"), "codex", HARNESS);
        tool(
            &rig.path("bin"),
            "codexbar",
            &format!(
                r#"
if [ "$3" = claude ]; then
    printf '%s\n' {GAUGE_STDERR:?} >&2
    exit 7
fi
printf '%s\n' '[{{"usage":{{"secondary":{{"usedPercent":12}}}},"extra":"{GAUGE_JSON}"}}]'
"#
            ),
        );
        let api = stand_in(&rig);
        let mut command = rig.cmd(&api);
        if let Some(filter) = filter {
            command.env("RUST_LOG", filter);
        }
        let runner = rig.run_with(command, "60");
        calls(&api, "/health", 1);
        let asks = calls(&api, "/asks", 1);
        assert_eq!(asks.len(), 1);
        let claim = &requests(&api, "/claims")[0].json();
        let launch = claim["launch"].as_str().unwrap();
        let relative_log = format!("logs/build/{launch}.log");
        let stderr = text(&runner.stop()).1;
        let worker_log = fs::read_to_string(rig.path(&relative_log)).unwrap();
        assert_eq!(
            fs::read_to_string(rig.path(&format!("trees/build/{launch}/packet-seen"))).unwrap(),
            format!("{PACKET}\n")
        );

        // Exercise the highest verbosity too, including foreign dependency targets.
        for marker in [PACKET, CARD_BODY, GAUGE_STDERR, GAUGE_JSON, PROMPT] {
            assert!(
                !stderr.contains(marker) && !worker_log.contains(marker),
                "leaked {marker} at {filter:?}:\n{stderr}\n{worker_log}"
            );
        }

        if filter == Some("off") {
            assert!(stderr.is_empty(), "{stderr}");
            assert!(!worker_log.contains("spawning harness"), "{worker_log}");
            continue;
        }
        let epoch = r#"epoch="demo""#;
        let started = [
            epoch,
            r#"lane="build""#,
            r#"card="run-me""#,
            r#"account="codex""#,
            launch,
        ];
        has(&stderr, &["pass began", epoch, " INFO "]);
        assert_eq!(stderr.matches("pass began").count(), 1, "{stderr}");
        has(&stderr, &["pass ended", epoch, "duration_ms=", " INFO "]);
        assert_eq!(stderr.matches("pass ended").count(), 1, "{stderr}");
        has(
            &stderr,
            &[&started[..], &["card start recorded", " INFO "]].concat(),
        );
        let launched = has(
            &stderr,
            &[&started[..], &["worker launched", &relative_log]].concat(),
        );
        let pid = launched
            .split_once("pid=")
            .unwrap()
            .1
            .split_whitespace()
            .next()
            .unwrap();
        assert!(pid.parse::<u32>().unwrap() > 0, "{launched}");
        // Seven starts are in the window. The second-oldest expires in 120 seconds.
        let frees = gauges::stamp(rig.now + 120);
        has(
            &stderr,
            &[
                "starts held",
                r#"lane="hourly""#,
                "hourly ceiling",
                "recent_starts=7",
                "ceiling=6",
                &format!("frees_at={frees}"),
            ],
        );
        has(
            &stderr,
            &[
                "starts held",
                r#"lane="review""#,
                r#"account="claude:review""#,
                "weekly gauge unread",
                "exit status: 7",
            ],
        );
        has(
            &stderr,
            &["starts held", r#"lane="paused""#, "lane paused by a fault"],
        );
        has(
            &stderr,
            &["starts held", r#"lane="resumed""#, r#"reason="capacity""#],
        );
        has(
            &stderr,
            &[
                "start failed",
                r#"lane="refused""#,
                "refused nothing_claimable",
            ],
        );
        assert!(
            stderr.lines().all(|line| line.contains(" cm::")),
            "{stderr}"
        );

        if matches!(filter, Some("cm=debug" | "trace")) {
            for (method, route, status) in [
                ("GET", "/v1/epochs/{epoch}/demand", "status=200"),
                ("GET", "/v1/epochs/{epoch}/events", "status=200"),
                (
                    "POST",
                    "/v1/epochs/{epoch}/lanes/{lane}/starts",
                    "status=409",
                ),
                ("GET", "/health", "status=200"),
            ] {
                has(
                    &stderr,
                    &[
                        "DEBUG",
                        "API call",
                        &format!("method={method}"),
                        route,
                        status,
                        "duration_ms=",
                    ],
                );
            }
            has(&stderr, &["DEBUG", "demand read", "lanes=6"]);
            has(&stderr, &["DEBUG", "events read", "count=10"]);
            has(
                &stderr,
                &[
                    "DEBUG",
                    "weekly gauge read",
                    r#"program="codexbar""#,
                    r#"provider="codex""#,
                    r#"source="auto""#,
                    "used_percent=12",
                ],
            );
            has(
                &stderr,
                &[
                    "DEBUG",
                    "weekly gauge read",
                    r#"provider="claude""#,
                    r#"source="cli""#,
                ],
            );
            has(&worker_log, &[&started[..], &["DEBUG", "spawning harness",
                r#"command=["codex", "exec", "--json", "--model", "<redacted>", "-", "<redacted>"]"#]].concat());
            assert!(!stderr.contains("spawning harness"), "{stderr}");
        } else {
            assert!(
                !stderr.contains("DEBUG") && !worker_log.contains("spawning harness"),
                "{stderr}\n{worker_log}"
            );
        }
    }
}

#[test]
fn an_api_only_filter_keeps_the_epoch_context() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["run-me"], 1, 0)]).serve();
    let out = rig
        .cmd(&api)
        .env("RUST_LOG", "cm::api=debug")
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(stdout, "build: start 1 for run-me\n");
    assert_eq!(stderr.lines().count(), 3, "{stderr}");
    for line in stderr.lines() {
        assert!(
            line.contains("DEBUG") && line.contains("API call") && line.contains(r#"epoch="demo""#),
            "{line}"
        );
    }
}

#[test]
fn loop_worker_api_errors_do_not_log_packet_or_card_text() {
    for (filter, report_status, last_line) in [
        ("trace", 409, "cm: refused not_holder"),
        ("off", 503, "unsent: "),
    ] {
        let rig = Rig::new();
        tool(
            &rig.path("bin"),
            "harness",
            &format!(
                "cat > packet-seen\nprintf '%s' '{}' > .cm/result.json",
                json!({"ask": CARD_BODY})
            ),
        );
        let api = rig.basic(vec![lane("build", &["run-me"], 1, 0)]);
        let first_claim = Cell::new(true);
        let first_report = Cell::new(true);
        let api = StandIn::start(move |req, _| match req.path.as_str() {
            p if p.ends_with("/claims") && first_claim.replace(false) => {
                (503, problem("store", PACKET))
            }
            p if p.ends_with("/claims") => {
                let mut reply = claimed(req, &api.base);
                reply["packet"] = json!(PACKET);
                (200, reply.to_string())
            }
            p if p.ends_with("/asks") && first_report.replace(false) => {
                (503, problem("store", PACKET))
            }
            p if p.ends_with("/asks") => {
                let body = req.json();
                let reason = body["reason"].as_str().unwrap();
                assert_eq!(reason, CARD_BODY);
                let code = if report_status == 409 {
                    "not_holder"
                } else {
                    "store"
                };
                (report_status, problem(code, reason))
            }
            _ => api.answer(req),
        });
        let mut command = rig.cmd(&api);
        command.env("RUST_LOG", filter);
        let runner = rig.run_with(command, "60");
        let starts = calls(&api, "/starts", 1);
        let start = starts[0].json();
        let launch = start["launch"].as_str().unwrap();
        let log = rig.path(&format!("logs/build/{launch}.log"));
        let worker_log = until(|| {
            let text = fs::read_to_string(&log).ok()?;
            text.lines()
                .any(|line| line.starts_with(last_line))
                .then_some(text)
        });
        let (_, runner_log) = text(&runner.stop());
        assert_eq!(requests(&api, "/claims").len(), 2);
        assert_eq!(requests(&api, "/asks").len(), 2);
        assert_eq!(
            fs::read_to_string(rig.path(&format!("trees/build/{launch}/packet-seen"))).unwrap(),
            PACKET,
        );
        for marker in [PACKET, CARD_BODY] {
            assert!(
                !worker_log.contains(marker),
                "RUST_LOG={filter}: {worker_log}"
            );
            assert!(
                !runner_log.contains(marker),
                "RUST_LOG={filter}: {runner_log}"
            );
        }
        assert_eq!(
            worker_log.matches("the API failed; sending again").count(),
            2,
            "{worker_log}"
        );
        if report_status == 503 {
            assert!(worker_log.contains("cm: the API failed"), "{worker_log}");
            assert!(
                rig.path(&format!("trees/build/{launch}/.cm/unsent.json"))
                    .is_file()
            );
        } else {
            let out = rig
                .cmd(&api)
                .args([
                    "ask",
                    "--lane",
                    "build",
                    "--claim",
                    "claim-run-me",
                    "--reason",
                    CARD_BODY,
                ])
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(1));
            assert_eq!(
                text(&out).1,
                format!("cm: refused not_holder: {CARD_BODY}\n")
            );
        }
    }
}

#[test]
fn loop_worker_redacts_errors_retrying_revision_registration() {
    let rig = Rig::new();
    commit(&rig.path("work"), &[DIRECT_GRANT], "Grant direct commits");
    rig.lane_table(&[("build", "codex-exec", "model-a", "high")], &["build"]);
    tool(
        &rig.path("bin"),
        "harness",
        r#"
git config user.email 't@example.invalid'
git config user.name t
cat > rule.md
printf '%s' '{"summary":"Update rule","adopt":["rule/r=rule.md"]}' > .cm/result.json
"#,
    );
    let api = rig.basic(vec![lane("build", &["run-me"], 1, 0)]);
    let first_result = Cell::new(true);
    let first_registration = Cell::new(true);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        p if p.ends_with("/claims") => {
            let mut reply = claimed(req, &api.base);
            reply["packet"] = json!(PACKET);
            (200, reply.to_string())
        }
        p if p.ends_with("/result") && first_result.replace(false) => (
            409,
            problem("unregistered", "register the adopted revision"),
        ),
        p if p.starts_with("/v1/revisions/rule/r?") => {
            let body = req.json();
            assert_eq!(body["text"], PACKET);
            if first_registration.replace(false) {
                return (503, problem("store", body["text"].as_str().unwrap()));
            }
            (409, problem("not_holder", "report already sent"))
        }
        _ => api.answer(req),
    });
    let runner = rig.run(&api, "60");
    let starts = calls(&api, "/starts", 1);
    let start = starts[0].json();
    let launch = start["launch"].as_str().unwrap();
    let log = rig.path(&format!("logs/build/{launch}.log"));
    let worker_log = until(|| {
        let text = fs::read_to_string(&log).ok()?;
        text.contains("receipt.kind=submitted").then_some(text)
    });
    runner.stop();
    assert_eq!(requests(&api, "/revisions/rule/r").len(), 2);
    assert_eq!(requests(&api, "/result").len(), 2);
    assert!(!worker_log.contains(PACKET), "{worker_log}");
    assert!(
        worker_log.contains("the API failed; sending again"),
        "{worker_log}"
    );
}
