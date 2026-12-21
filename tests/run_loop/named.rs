use super::*;

fn health(version: &str) -> (u16, String) {
    let mut reply: Value = serde_json::from_str(HEALTH).unwrap();
    reply["version"] = json!(version);
    (200, reply.to_string())
}

fn live(cards: Value) -> (u16, String) {
    let mut reply = board(json!([]));
    reply["cards"] = cards;
    (200, reply.to_string())
}

fn card(name: &str, lane: &str) -> Value {
    json!({"card":name, "lane":lane, "state":"planned", "waits_on":[], "stale":[]})
}

fn serve(answer: impl Fn(&Request) -> (u16, String) + Send + 'static) -> StandIn {
    StandIn::start(move |req, _| {
        if let Some(id @ ("A" | "B")) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            let mut view = expired_view(&json!("past"), 1);
            view["line"] = card(id, "build");
            return (200, view.to_string());
        }
        answer(req)
    })
}

fn named(rig: &Rig, api: &StandIn) -> Runner {
    rig.run_with_args(rig.cmd(api), "1", &["--card", "A", "--card", "B"])
}

#[test]
fn only_named_trees_take_slots_behind_other_heads() {
    let rig = Rig::new();
    let lanes = ["build", "preflight", "triage", "review", "merge"];
    rig.configure(&lanes.map(|name| (name, "codex-exec", "model-a", "high")));
    token(&rig.path("tokens"), "demo", "work", Some("ship"));
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        "{settings}
[repositories]
'o/r' = {:?}
[lanes.ship]
logs = 'logs/ship'
",
        rig.path("origin.git")
    ));
    // B has shipped. Its bug, the child under that bug, and gates on
    // that child are still live, in reverse ancestry order on the board.
    let mut bug = card("issue", "triage");
    bug["subject"] = json!("b");
    let mut child = card("successor", "merge");
    child["parent"] = json!("ISSUE");
    let mut cards = vec![card("a", "build"), card("A~unrelated", "build")];
    let mut rows = vec![
        lane("build", &["A~unrelated", "a"], 1, 0),
        lane("triage", &["pending", "earlier", "issue"], 2, 1),
        lane("merge", &["other", "successor"], 1, 0),
    ];
    for (name, gate) in [("preflight", "pre"), ("review", "judge"), ("ship", "land")] {
        let mut line = card(gate, name);
        line["subject"] = json!("successor");
        cards.push(line);
        rows.push(lane(name, &["head", gate], 1, 0));
    }
    cards.extend([child, bug]);
    let state = rig.basic(rows);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD if state.starts.borrow().is_empty() => live(json!(cards)),
        BOARD => live(json!([card("A~unrelated", "build")])),
        // Exercise both worker paths through their actual claim requests.
        path if path.ends_with("/claims") => (409, problem("nothing_claimable", "finished")),
        _ => state.answer(req),
    });
    let out = named(&rig, &api).finish();
    let (stdout, log) = text(&out);
    assert!(log.contains("nothing live under A, B"), "{log}");
    assert_eq!(requests(&api, "/starts").len(), 6, "{stdout}\n{log}");
    let claims = calls(&api, "/claims", 6);
    assert_eq!(claims.len(), 6);
    for (lane, name) in [
        ("build", "a"),
        ("preflight", "pre"),
        ("review", "judge"),
        ("triage", "issue"),
        ("merge", "successor"),
        ("ship", "land"),
    ] {
        let claim = requests(&api, &format!("/{lane}/claims"));
        assert_eq!(claim[0].json()["card"], name, "{stdout}\n{log}");
    }
}

#[test]
fn names_people_and_outside_blockers_even_through_a_gate() {
    let rig = Rig::new();
    let mut subject = card("a", "build");
    subject["state"] = json!("submitted");
    subject["waits_on"] = json!([{"card":"gate","lane":"decide"}]);
    let mut gate = card("gate", "decide");
    gate["subject"] = json!("A");
    let mut other = card("B", "build");
    other["waits_on"] = json!([{"card":"dependency","lane":"build"}]);
    let state = rig.basic(vec![
        lane("build", &["dependency"], 1, 0),
        json!({"lane":"DECIDE","claimable":["gate"],"starts_pending":0,"starts_unclaimed":0}),
    ]);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.10.0"),
        BOARD => live(json!([subject, gate, other, card("dependency", "build")])),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    for line in [
        "a waits on gate",
        "gate needs a person on decide",
        "B waits on dependency outside the set",
    ] {
        assert!(log.contains(line), "{log}");
    }
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn old_api_cannot_record_a_start() {
    let rig = Rig::new();
    let api = StandIn::start(|_, _| health("0.2.10"));
    let out = named(&rig, &api).output();
    assert!(!out.status.success());
    let err = text(&out).1;
    assert!(err.contains("0.2.11") && err.contains("0.2.10"), "{err}");
    let seen = api.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/health");
}

#[test]
fn standing_loop_yields_until_the_named_process_dies() {
    let rig = Rig::new();
    fs::write(rig.path("home/hold-worker"), "").unwrap();
    let service = rig.basic(vec![lane("build", &["first", "next"], 1, 0)]);
    let ready = rig.path("home/let-worker-finish");
    let standing = serve(move |req| {
        if req.path == DEMAND && !service.starts.borrow().is_empty() && !ready.exists() {
            return (200, json!({"lanes":[lane("build", &[], 0, 0)]}).to_string());
        }
        service.answer(req)
    });
    let runner = rig.run(&standing, "1");
    let first = calls(&standing, "/claims", 1);
    let launch = first[0].json()["launch"].as_str().unwrap().to_owned();
    until(|| {
        rig.path(&format!("trees/build/{launch}/worker-ready"))
            .exists()
            .then_some(())
    });
    // Separate request logs, same epoch and state directory.
    let state = rig.basic(vec![lane("build", &["next"], 0, 0)]);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([card("A", "build")])),
        _ => state.answer(req),
    });
    let mut active = named(&rig, &api);
    calls(&api, BOARD, 1);
    let second = named(&rig, &api).output();
    assert!(!second.status.success());
    let err = text(&second).1;
    let child = active.0.as_mut().unwrap();
    assert!(
        err.contains(&format!("pid {} for A, B", child.id())),
        "{err}"
    );
    fs::write(rig.path("home/let-worker-finish"), "").unwrap();
    calls(&standing, "/asks", 1);
    calls(&api, BOARD, 4);
    assert_eq!(requests(&standing, "/starts").len(), 1);
    assert!(requests(&api, "/starts").is_empty());
    child.kill().unwrap();
    assert!(!active.output().status.success());
    calls(&standing, "/asks", 2);
    let log = text(&runner.stop()).1;
    assert_eq!(
        log.matches("holding starts while a named run holds demo")
            .count(),
        1,
        "{log}"
    );
    assert_eq!(requests(&standing, "/claims")[1].json()["card"], "next");
}

#[test]
fn limits_and_pending_starts_still_hold_named_work() {
    for hold in ["spend", "pending", "ceiling", "weekly"] {
        let rig = Rig::new();
        let mut state = rig.basic(vec![lane(
            "build",
            &["head", "A"],
            1,
            u32::from(hold == "pending"),
        )]);
        let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
        match hold {
            "spend" => rig.settings(&format!("[run]\nspend_limit_usd = 0\n{settings}")),
            "ceiling" => {
                rig.settings(&format!("[run]\nceiling = 1\n{settings}"));
                wasted_start(&mut state.events, "build", rig.now - 30, 1);
            }
            "weekly" => fs::write(
                rig.path("home/gauge-codex.json"),
                r#"[{"usage":{"secondary":{"usedPercent":96}}}]"#,
            )
            .unwrap(),
            _ => {}
        }
        let api = serve(move |req| match req.path.as_str() {
            "/health" => health("0.2.11"),
            BOARD => live(json!([card("A", "build")])),
            _ => state.answer(req),
        });
        let runner = named(&rig, &api);
        calls(&api, BOARD, 2);
        let log = text(&runner.stop()).1;
        assert!(requests(&api, "/starts").is_empty(), "{hold}: {log}");
        assert_eq!(
            rig.path("home/gauge-calls").exists(),
            hold == "weekly",
            "{hold}: {log}"
        );
        if hold == "spend" {
            assert!(log.contains("limit $0.00"), "{log}");
        }
    }
}

#[test]
fn renews_tokens_without_epoch_duties() {
    let rig = Rig::new();
    let mut state = rig.basic(vec![
        lane("build", &["A"], 1, 0),
        lane("broken", &["other"], 1, 0),
        lane("stale", &["old"], 1, 0),
    ]);
    let old = rig.now - 2 * 86400;
    state.events[0]["at"] = json!(old);
    state
        .events
        .extend((2..5).map(|i| start_event(i, "broken", old)));
    let token = rig.path("tokens/demo/build.jwt");
    let before = fs::read(&token).unwrap();
    tool(&rig.path("bin"), "gh", "touch \"$HOME/gh-called\"; exit 1");
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        r#"{settings}
[adjudicate]
skill = "skill.md"
logs = "logs/adjudicate"
sessions = "sessions"
[adjudicate.epochs.demo]
harness = "codex-exec"
model = "model-j"
effort = "medium"
[release]
repository = "o/r"
every = 1
workflow = "release.yml"
tag_prefix = "v"
chart_tag_prefix = "chart-"
jobs = ["publish"]
card_prefix = "card/"
"#
    ));
    let finished = Cell::new(false);
    let api = serve(move |req| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            BOARD if !finished.get() => return live(json!([card("A", "build")])),
            p if p.ends_with("/asks") => finished.set(true),
            _ => {}
        }
        state.answer(req)
    });
    let out = named(&rig, &api).finish();
    assert_eq!(requests(&api, "/asks").len(), 1, "{:?}", text(&out));
    assert_ne!(fs::read(token).unwrap(), before);
    assert!(!rig.path("home/gh-called").exists());
    for req in api.requests() {
        assert!(
            matches!(
                req.path.as_str(),
                "/health"
                    | BOARD
                    | DEMAND
                    | EVENTS
                    | "/v1/epochs/demo/cards/A"
                    | "/v1/epochs/demo/cards/B"
            ) || ["/build/starts", "/build/claims", "/asks"]
                .iter()
                .any(|s| req.path.ends_with(s)),
            "unexpected request {}",
            req.path
        );
    }
}

#[test]
fn replacement_under_a_shipped_bug_survives_a_cold_start() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["head", "replacement"], 1, 0)]);
    let mut replacement = card("replacement", "build");
    replacement["parent"] = json!("issue");
    let mut bug = expired_view(&json!("prior"), 1);
    bug["line"] = card("issue", "triage");
    bug["line"]["subject"] = json!("A");
    bug["line"]["state"] = json!("shipped");
    bug["detail"]["standing"] = json!({"kind":"done", "submission":{"adopts":[]}});
    let reads = Cell::new(0);
    let done = Cell::new(false);
    let api = serve(move |req| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            // The generic stand-in removes the head for each start. This
            // worker took the replacement, so leave the head in place.
            DEMAND if !state.starts.borrow().is_empty() => {
                return (
                    200,
                    json!({"lanes":[lane("build", &["head"], 0, 0)]}).to_string(),
                );
            }
            BOARD if !done.get() => return live(json!([replacement])),
            "/v1/epochs/demo/cards/issue" => {
                reads.set(reads.get() + 1);
                if reads.get() == 1 {
                    return (503, problem("store", "try again"));
                }
                return (200, bug.to_string());
            }
            p if p.ends_with("/asks") => done.set(true),
            _ => {}
        }
        state.answer(req)
    });
    let out = named(&rig, &api).finish();
    assert_eq!(requests(&api, "/starts").len(), 1, "{:?}", text(&out));
    assert_eq!(requests(&api, "/claims")[0].json()["card"], "replacement");
    assert_eq!(requests(&api, "/asks").len(), 1);
}

#[test]
fn a_person_only_epoch_still_reads_the_board() {
    let rig = Rig::new();
    let state = rig.basic(vec![json!({"lane":"owner","claimable":["A"],
        "starts_pending":0,"starts_unclaimed":0})]);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([card("A", "owner")])),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert!(log.contains("A needs a person on owner"), "{log}");
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn reloading_cannot_drop_the_epoch_lock_between_named_passes() {
    let rig = Rig::new();
    let api = rig.basic(vec![]).serve();
    let out = rig
        .run_with_args(
            rig.cmd(&api),
            "1",
            &["--card", "A", "--reload-from", "work"],
        )
        .output();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    assert!(api.requests().is_empty());
}

#[test]
fn cancels_a_standing_worker_before_finishing() {
    let rig = Rig::new();
    fs::write(rig.path("home/hold-worker"), "").unwrap();
    let state = rig.basic(vec![lane("build", &["other"], 1, 0)]);
    let first = state.serve();
    let runner = rig.run(&first, "60");
    let launch = calls(&first, "/claims", 1)[0].json()["launch"].clone();
    let id = launch.as_str().unwrap();
    until(|| {
        rig.path(&format!("trees/build/{id}/worker-ready"))
            .exists()
            .then_some(())
    });
    runner.stop();

    let mut state = rig.basic(vec![]);
    let mut start = start_event(2, "build", rig.now);
    start["launch"] = launch.clone();
    state.events.extend([
        start,
        claim_event(3, "build", rig.now, &launch, "other", 1),
        json!({"seq":4,"at":rig.now,"actor":"test","verb":"cancel",
            "receipt":{"kind":"cancelled","cards":["other"]}}),
    ]);
    let api = serve(move |req| {
        if req.path == "/health" {
            health("0.2.11")
        } else {
            state.answer(req)
        }
    });
    named(&rig, &api).finish();
    let cancelled = rig
        .path(&format!("logs/build/{id}.setup.cancelled"))
        .exists();
    if !cancelled {
        fs::write(rig.path("home/let-worker-finish"), "").unwrap();
    }
    let log = fs::File::open(rig.path(&format!("logs/build/{id}.log"))).unwrap();
    until(|| log.try_lock().ok());
    assert!(cancelled);
    assert!(requests(&first, "/asks").is_empty());
}

#[test]
fn paused_and_unconfigured_lanes_end_the_hold() {
    let rig = Rig::new();
    let state = rig.basic(vec![
        lane("build", &[], 1, 0),
        lane("unconfigured", &["B"], 1, 0),
    ]);
    let mut fault = card("repair", "owner");
    fault["subject_lane"] = json!("BUILD");
    let mut paused = board(json!([{"lane":"build","paused":true}]));
    paused["cards"] = json!([card("A", "build"), card("B", "unconfigured"), fault]);
    let first = Cell::new(true);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD if first.replace(false) => (200, paused.to_string()),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert_eq!(requests(&api, BOARD).len(), 1, "{log}");
    for why in ["A", "paused", "repair", "B", "unconfigured", "settings"] {
        assert!(log.contains(why), "{why}: {log}");
    }
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn dead_and_missing_origin_lanes_stop_without_filing() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("review", "codex-exec", "model-a", "high"),
    ]);
    let mut state = rig.basic(vec![
        lane("build", &["A"], 1, 0),
        lane("review", &["B"], 1, 0),
    ]);
    state
        .events
        .extend((2..5).map(|seq| start_event(seq, "build", rig.now - 601)));
    state.events.push(start_event(5, "review", rig.now - 601));
    create(&rig.path("logs/review"));
    fs::write(
        rig.path("logs/review/old-5.setup.json"),
        json!({"setup":"not_in_origin","commit":"missing-commit","origin":"local-origin"})
            .to_string(),
    )
    .unwrap();
    let first = Cell::new(true);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD if first.replace(false) => live(json!([card("A", "build"), card("B", "review")])),
        path if path.ends_with("/starts") => (409, problem("nothing_claimable", "held")),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    assert!(requests(&api, "/faults").is_empty());
    assert!(
        log.contains("3 starts in a row on build")
            && log.contains("missing-commit")
            && log.contains("local-origin"),
        "{log}"
    );
}

#[test]
fn missing_name_refused_before_demand() {
    let rig = Rig::new();
    let state = rig.basic(vec![]);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        "/v1/epochs/demo/cards/typo" => (404, problem("no_such_card", "missing")),
        _ => state.answer(req),
    });
    let out = rig
        .run_with_args(rig.cmd(&api), "1", &["--card", "A", "--card", "typo"])
        .output();
    assert!(
        !out.status.success() && text(&out).1.contains("typo"),
        "{:?}",
        text(&out)
    );
    assert!(requests(&api, DEMAND).is_empty());
}

#[test]
fn bad_signing_key_releases_the_epoch() {
    for at_start in [true, false] {
        let rig = Rig::new();
        if at_start {
            fs::write(&rig.key, "bad key").unwrap();
        }
        let key = rig.key.clone();
        let first = Cell::new(true);
        let state = rig.basic(vec![lane("build", &[], 0, 0)]);
        let api = serve(move |req| match req.path.as_str() {
            "/health" => health("0.2.11"),
            BOARD if first.replace(false) => {
                fs::write(&key, "bad key").unwrap();
                live(json!([card("A", "build")]))
            }
            _ => state.answer(req),
        });
        let out = named(&rig, &api).output();
        assert!(
            !out.status.success() && text(&out).1.contains("renewal"),
            "{:?}",
            text(&out)
        );
        if at_start {
            assert!(requests(&api, DEMAND).is_empty());
        }
    }
}
#[test]
fn no_queue_releases_without_pausing_ship() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    ship::checkout_origin(&rig, "o/r.git");
    let state = rig.basic(vec![lane("ship", &["gate"], 1, 0)]);
    let mut gate = card("gate", "ship");
    gate["subject"] = json!("A");
    let pull = json!({"id":"PR","state":"OPEN","mergeable":"MERGEABLE","baseRefName":"main",
        "headRefOid":state.base,"isMergeQueueEnabled":false,"mergeCommit":null,
        "mergeQueueEntry":null,"timelineItems":{"nodes":[]}});
    let response = json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":pull}}});
    tool(&rig.path("bin"), "gh", &format!("echo '{response}'"));
    let released = Cell::new(false);
    let api = serve(move |req| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            BOARD if !released.get() => return live(json!([gate])),
            "/v1/epochs/demo/cards/gate" => return ship::gate("gate"),
            p if p.ends_with("/claims") => {
                return ship::ship_claim("gate", "gate", "o/r", &state.base);
            }
            p if p.ends_with("/release") => released.set(true),
            _ => {}
        }
        state.answer(req)
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert!(requests(&api, "/faults").is_empty(), "{log}");
    let releases = requests(&api, "/release");
    assert_eq!(releases.len(), 1, "{log}");
    assert!(
        releases[0].json()["reason"]
            .as_str()
            .unwrap()
            .contains("has no merge queue")
    );
}

#[test]
fn killed_named_start_reserves_its_card_in_the_standing_loop() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["head", "A"], 2, 0)]);
    let (resume, wait) = mpsc::channel();
    let api = serve(move |req| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            BOARD => return live(json!([card("A", "build")])),
            p if p.ends_with("/starts") => {
                let _ = wait.recv_timeout(WAIT);
            }
            _ => {}
        }
        state.answer(req)
    });
    let mut runner = named(&rig, &api);
    let start = calls(&api, "/starts", 1)[0].json();
    runner.0.as_mut().unwrap().kill().unwrap();
    assert!(!runner.output().status.success());
    resume.send(()).unwrap();
    let mut state = rig.basic(vec![lane("build", &["head", "A"], 2, 1)]);
    let mut event = start_event(2, "build", rig.now);
    event["launch"] = start["launch"].clone();
    state.events.push(event);
    let standing = state.serve();
    let runner = rig.run(&standing, "60");
    calls(&standing, "/asks", 1);
    runner.stop();
    let claims = requests(&standing, "/claims");
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].json()["card"], "head");
}
