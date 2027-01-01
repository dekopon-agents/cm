use super::*;

pub(super) fn health(version: &str) -> (u16, String) {
    let mut reply: Value = serde_json::from_str(HEALTH).unwrap();
    reply["version"] = json!(version);
    (200, reply.to_string())
}

pub(super) fn live(cards: Value) -> (u16, String) {
    let mut reply = board(json!([]));
    reply["cards"] = cards;
    (200, reply.to_string())
}

pub(super) fn card(name: &str, lane: &str) -> Value {
    json!({"card":name, "lane":lane, "state":"planned", "waits_on":[], "stale":[]})
}

pub(super) fn serve(answer: impl Fn(&Request) -> (u16, String) + Send + 'static) -> StandIn {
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
    every_kind_of_card(&["--card", "A", "--card", "B"]);
}

/// The standing loop runs a preflight, a build, a bug, a merge, both reviews, a ship and an
/// adjudication on settings with no `[lanes]` at all, each in its lane's folders beside them.
#[test]
fn settings_without_lanes_run_every_kind_of_card() {
    every_kind_of_card(&[]);
}

#[test]
fn repository_motorcade_drives_gates_bugs_children_and_ship() {
    every_kind_of_card(&["--card", "A", "--card", "B", "--repo", "o/r"]);
}

fn every_kind_of_card(cards: &[&str]) {
    let standing = cards.is_empty();
    let scoped = cards.contains(&"--repo");
    use repositories::{reply, target};
    let scene = merge::Scene::new();
    let rig = &scene.rig;
    let steps = [
        ("preflight", "pre"),
        ("build", "a"),
        ("triage", "issue"),
        ("merge", "card-1"),
        ("second", "judge-2"),
        ("review", "judge"),
        ("ship", "land"),
    ];
    let lanes = ["build", "preflight", "triage", "review", "merge"];
    let mut kits = lanes
        .map(|name| (name, "codex-exec", "model-a", "high"))
        .to_vec();
    kits.push(("second", "claude-print", "claude-model-a", "high"));
    rig.configure(&kits);
    script_lane(rig, "ship");
    token(&rig.path("tokens"), "demo", "work", Some("ship"));
    create(&rig.path("home/.claude-account"));
    fs::write(rig.path("skill.md"), "Adjudicate the yield.\n").unwrap();
    rig.settings(&format!(
        r#"{}
[run]
[adjudicate]
skill = "skill.md"
[adjudicate.epochs.demo]
harness = "claude-print"
model = "claude-model-b"
effort = "low"
"#,
        default_harnesses()
    ));
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
case "$(cat)" in
    # The review judges a pull request, so its change follows the packet.
    preflight|review*"diff --git a/source b/source"*)
        if [ -n "$CLAUDE_CONFIG_DIR" ]; then
            {CLAUDE_COMMAND}
        else
            {CODEX_COMMAND}
        fi
        echo '{{"verdict":"accept","findings":[],"blocked":null}}' > .cm/result.json ;;
    build) echo '{{"ask":"test worker finished"}}' > .cm/result.json ;;
    bug) echo '{{"result":"none"}}' > .cm/result.json ;;
    work) {} ;;
    *Adjudicate*) echo session on $1 $CLAUDE_CONFIG_DIR ;;
    *) exit 1 ;;
esac
"#,
            merge::RESOLVE
        ),
    );
    tool(
        &rig.path("bin"),
        "gh",
        &format!(
            r#"{REST}
case $call in
    list|read) {} ;;
    *) {} ;;
esac
"#,
            merge::FORGE,
            ship::QUEUE
        ),
    );

    let state = rig.basic(vec![]);
    let accepted = scene.accepted.clone();
    let home = rig.path("home");
    let work = rig.path("work");
    let step = Cell::new(0);
    let revision = RefCell::new(Value::Null);
    let pins = ["A", "B", "change", "pending", "earlier"]
        .map(|id| (id, repositories::filed(rig, id, "o/r")));
    let head = (!standing).then_some("head");
    let api = StandIn::start(move |req, _| {
        let path = req.path.as_str();
        for (id, pin) in &pins {
            if path.ends_with(&format!("/cards/{id}")) {
                return (200, pin.clone());
            }
        }
        if path.ends_with("/cards/head") {
            return ship::gate("head");
        }
        if path == "/v1/epochs/demo/yields" {
            let line = adjudicate::yield_line(adjudicate::YIELD, 41);
            return (200, json!({ "yields": [line] }).to_string());
        }
        if path == "/health" {
            return health("0.2.11");
        }
        // The adjudicator's packet reads the yield and the card it is about.
        if let Some(card @ ("a" | adjudicate::YIELD)) = path.strip_prefix("/v1/epochs/demo/cards/")
        {
            return (200, adjudicate::yield_view(card).to_string());
        }
        if path == adjudicate::MOVES {
            return (200, adjudicate::move_list(adjudicate::YIELD).to_string());
        }
        let Some(&(worker, id)) = steps.get(step.get()) else {
            if path == BOARD {
                return live(json!([card("A~unrelated", "build")]));
            }
            return state.answer(req);
        };
        if path == DEMAND {
            let row = if state.starts.borrow().contains_key(worker) {
                lane(worker, &["head"], 0, 0)
            } else if worker == "triage" && !standing {
                lane(worker, &["pending", "earlier", id], 2, 1)
            } else {
                let cards: Vec<_> = head.into_iter().chain([id]).collect();
                lane(worker, &cards, if scoped { 2 } else { 1 }, 0)
            };
            return (200, json!({"lanes":[row]}).to_string());
        }
        if path == BOARD {
            let mut line = card(id, worker);
            let mut cards = vec![card("A~unrelated", "build")];
            match worker {
                "preflight" => line["subject"] = json!("a"),
                // B has shipped. Its bug and the replacement under that bug
                // disappear in turn as the gates on the replacement open.
                "triage" => line["subject"] = json!("b"),
                "merge" => line["parent"] = json!("ISSUE"),
                "second" | "review" | "ship" => {
                    line["subject"] = json!("card-1");
                    let mut child = card("card-1", "merge");
                    child["parent"] = json!("issue");
                    child["state"] = json!("submitted");
                    child["waits_on"] = json!([{"lane":worker,"card":id}]);
                    cards.push(child);
                }
                _ => {}
            }
            if scoped {
                // Both earlier triage names need known ancestry. Either could
                // otherwise be taken by a claim naming the family agent.
                if worker == "triage" {
                    cards.extend([card("pending", worker), card("earlier", worker)]);
                }
                let mut competitor = card("head", worker);
                competitor["subject"] = json!("change");
                cards.push(competitor);
            }
            cards.insert(0, line);
            return live(json!(cards));
        }
        if path.ends_with("/claims") {
            assert_eq!(req.json()["card"], id);
            let mut target = target("card-1", "o/r");
            let claim = match worker {
                "preflight" => reply(id, worker, Some(target), None),
                "build" => {
                    target["branch"] = json!("card/demo/a");
                    target["base"] = json!({"from":"preflight","commit":state.base});
                    let mut claim = reply(id, "work", Some(target), None);
                    claim["packet"] = json!("build\n");
                    claim
                }
                "triage" => reply(id, "bug", None, None),
                "merge" => {
                    target["base"] = json!({"from":"accepted","commit":accepted});
                    reply(id, "work", Some(target), None)
                }
                "second" | "review" | "ship" => {
                    let kind = if worker == "second" { "review" } else { worker };
                    let mut claim = reply(id, kind, Some(target), None);
                    claim["judges"] = revision.borrow().clone();
                    claim
                }
                _ => unreachable!(),
            };
            return (200, claim.to_string());
        }
        if path.ends_with("/cards/land") {
            return ship::gate(id);
        }
        if path.ends_with("/landing") {
            return ship::marked(req);
        }
        let receipt = if path.ends_with("/notes") {
            json!({"kind":"noted","card":id})
        } else if path.ends_with("/result") || path.ends_with("/asks") {
            assert_eq!(path.ends_with("/asks"), worker == "build");
            step.set(step.get() + 1);
            let body = req.json();
            if worker == "merge" {
                *revision.borrow_mut() = body["revision"].clone();
            }
            if worker == "review" {
                sh(&work, &["fetch", "origin", "card/demo/card-1"]);
                sh(&work, &["push", "origin", "FETCH_HEAD:refs/pull/1/head"]);
                let merge = commit(&work, &[("source", "resolved\n")], "squashed");
                ship::queue(
                    &home,
                    "r",
                    revision.borrow()["head"].as_str().unwrap(),
                    &merge,
                );
            }
            if body["kind"] != "verdict" {
                return state.answer(req);
            }
            json!({"kind":"judged","card":id,"verdict":"accept"})
        } else {
            return state.answer(req);
        };
        (
            200,
            json!({"repeated":false,"receipt":receipt,"opened":[]}).to_string(),
        )
    });
    let mut command = rig.cmd(&api);
    command
        .env("ACCEPTED", &scene.accepted)
        .env("CM_SHIP_MINUTE_MS", "200");
    let runner = rig.run_with_args(command, "1", cards);
    // Each worker now delivers its run before reporting. Bound the wait for
    // each step, including the build's ask, across the sequential starts.
    for completed in 1..=steps.len() {
        until(|| {
            let reports = requests(&api, "/result").len() + requests(&api, "/asks").len();
            (reports >= completed || !requests(&api, "/release").is_empty()).then_some(())
        });
    }
    let releases = requests(&api, "/release");
    assert!(
        releases.is_empty(),
        "{:?}",
        releases.iter().map(Request::json).collect::<Vec<_>>()
    );
    let out = if standing {
        let logs = rig.path("adjudicate/logs");
        until(|| {
            let ran = fs::read_dir(&logs).ok()?.any(|entry| {
                let log = fs::read_to_string(entry.unwrap().path()).unwrap();
                log.contains("session on claude-model-b") && log.contains(".claude-account")
            });
            ran.then_some(())
        });
        runner.stop()
    } else {
        runner.finish()
    };
    let (stdout, log) = text(&out);
    assert_eq!(log.contains("nothing live under A, B"), !standing, "{log}");
    assert_eq!(
        requests(&api, "/starts").len(),
        steps.len(),
        "{stdout}\n{log}"
    );
    assert_eq!(requests(&api, "/claims").len(), steps.len());
    for (lane, name) in steps {
        let claim = requests(&api, &format!("/{lane}/claims"));
        let claim = claim[0].json();
        assert_eq!(claim["card"], name, "{stdout}\n{log}");
        let launch = claim["launch"].as_str().unwrap();
        assert!(rig.path(&format!("logs/{lane}/{launch}.log")).is_file());
        let tree = rig.path(&format!("trees.noindex/{lane}/{launch}"));
        assert_eq!(tree.is_dir(), lane != "ship", "{lane}: {log}");
    }
    let result = |card| requests(&api, &format!("/claim-{card}/result"))[0].json();
    let head = scene.tip();
    assert_ne!(head, scene.accepted);
    assert_eq!(result("card-1")["revision"]["head"], head);
    for judge in ["judge", "judge-2"] {
        assert_eq!(result(judge)["verdict"], "accept");
    }
    assert_eq!(
        fs::read_to_string(rig.path("home/r-enqueued"))
            .unwrap()
            .trim(),
        head
    );
    assert_eq!(result("land")["verdict"], "accept");
    assert_eq!(
        result("land")["merge_commit"],
        sh(&rig.path("work"), &["rev-parse", "main"])
    );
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
        rig.path(&format!("trees.noindex/build/{launch}/worker-ready"))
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
fn temporary_holds_keep_named_work_waiting() {
    for hold in ["capacity", "pending", "ceiling", "unread"] {
        let rig = Rig::new();
        let mut state = rig.basic(vec![lane(
            "build",
            &["head", "A"],
            u32::from(hold != "capacity"),
            u32::from(hold == "pending"),
        )]);
        match hold {
            "ceiling" => {
                let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
                rig.settings(&format!("[run]\nceiling = 1\n{settings}"));
                wasted_start(&mut state.events, "build", rig.now - 30, 1);
            }
            "unread" => fs::write(rig.path("home/gauge-codex.json"), "bad JSON").unwrap(),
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
            hold == "unread",
            "{hold}: {log}"
        );
    }
}

fn hold_weekly(rig: &Rig) {
    fs::write(
        rig.path("home/gauge-codex.json"),
        r#"[{"usage":{"secondary":{"usedPercent":96}}}]"#,
    )
    .unwrap();
}

#[test]
fn limits_need_two_matching_passes_without_unknown_pending_starts() {
    for weekly in [false, true] {
        let rig = Rig::new();
        if weekly {
            hold_weekly(&rig);
        } else {
            let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
            rig.settings(&format!("[run]\nspend_limit_usd = 0\n{settings}"));
        }
        let state = rig.basic(vec![]);
        let mut subject = card("B", "build");
        subject["state"] = json!("submitted");
        subject["waits_on"] = json!([{"card":"A","lane":"build"}]);
        let pass = Cell::new(0);
        let api = serve(move |req| match req.path.as_str() {
            "/health" => health("0.2.11"),
            DEMAND => {
                pass.set(pass.get() + 1);
                // The pending start could be for A even though head is first.
                let pending = u32::from(matches!(pass.get(), 2 | 3));
                let row = lane("build", &["head", "A"], 2, pending);
                (200, json!({"lanes":[row]}).to_string())
            }
            // The first pass after the start clears sees only A. Adding B
            // requires a fresh pair of matching passes.
            BOARD if pass.get() < 5 => live(json!([card("A", "build")])),
            BOARD => live(json!([card("A", "build"), subject])),
            _ => state.answer(req),
        });
        let log = text(&named(&rig, &api).finish()).1;
        assert_eq!(requests(&api, BOARD).len(), 6, "{log}");
        assert!(requests(&api, "/starts").is_empty(), "{log}");
        assert_eq!(rig.path("home/gauge-calls").exists(), weekly);
        assert_eq!(log.matches("B waits on A").count(), 1, "{log}");
        if weekly {
            logging::has(&log, &["cm run: A ", "codex weekly gauge", "96%"]);
        } else {
            logging::has(&log, &["cm run: A ", "spent $0.00", "limit $0.00"]);
        }
    }
}

#[test]
fn a_card_moving_between_demand_and_board_escapes_the_old_weekly_hold() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    hold_weekly(&rig);
    let state = rig.basic(vec![lane("review", &["A"], 1, 0)]);
    let pass = Cell::new(0);
    let done = Cell::new(false);
    let api = serve(move |req| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            DEMAND if pass.get() < 2 => {
                return (
                    200,
                    json!({"lanes":[lane("build", &["A"], 1, 0)]}).to_string(),
                );
            }
            BOARD if !done.get() => {
                pass.set(pass.get() + 1);
                let lane = if pass.get() == 1 { "build" } else { "review" };
                return live(json!([card("A", lane)]));
            }
            p if p.ends_with("/asks") => done.set(true),
            _ => {}
        }
        state.answer(req)
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert_eq!(requests(&api, "/review/claims").len(), 1, "{log}");
    assert_eq!(requests(&api, "/asks").len(), 1, "{log}");
    assert!(!log.contains("cm run: A held"), "{log}");
}

#[test]
fn weekly_ceiling_ends_named_work_only_after_other_lanes_finish() {
    let rig = Rig::new();
    rig.profiles(&[("review", "example")]);
    hold_weekly(&rig);
    let state = rig.basic(vec![
        lane("build", &["head", "A"], 1, 0),
        lane("review", &["B"], 1, 0),
    ]);
    let done = Cell::new(false);
    let api = serve(move |req| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            BOARD if !done.get() => return live(json!([card("A", "build"), card("B", "review")])),
            BOARD => return live(json!([card("A", "build")])),
            p if p.ends_with("/asks") => done.set(true),
            _ => {}
        }
        state.answer(req)
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert!(requests(&api, BOARD).len() >= 2, "{log}");
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert_eq!(requests(&api, "/review/claims")[0].json()["card"], "B");
    assert_eq!(requests(&api, "/asks").len(), 1, "{log}");
    logging::has(&log, &["cm run: A ", "codex weekly gauge", "96%"]);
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
[adjudicate.epochs.demo]
harness = "codex-exec"
model = "model-j"
effort = "medium"
[prices.model-j]
input = 2
cached_input = 0
cache_write = 0
output = 0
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
    assert_eq!(
        requests(&api, EVENTS)[1].path,
        format!("{EVENTS}?after=4&lineage=l-1")
    );
    assert_ne!(fs::read(token).unwrap(), before);
    assert!(!rig.path("home/gh-called").exists());
    // The loop can send the same run again before the worker records its receipt.
    let mut ids = BTreeSet::new();
    for req in requests(&api, "/runs") {
        assert_eq!(req.method, "POST");
        let run = req.json();
        assert_eq!(run["card"], "A");
        ids.insert(run["id"].as_str().unwrap().to_owned());
    }
    assert_eq!(ids.len(), 1, "{ids:?}");
    // It would replace what the standing loop said of the releases.
    assert!(requests(&api, LOOP).is_empty());
    for req in api.workflow() {
        assert!(
            matches!(
                req.path.as_str(),
                "/health" | BOARD | DEMAND | "/v1/epochs/demo/cards/A" | "/v1/epochs/demo/cards/B"
            ) || events_read(&req)
                || ["/build/starts", "/build/claims", "/asks"]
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
    let state = rig.basic(vec![json!({"lane":"disputes","claimable":["A"],
        "starts_pending":0,"starts_unclaimed":0})]);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([card("A", "disputes")])),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert!(log.contains("A needs a person on disputes"), "{log}");
    assert!(requests(&api, "/starts").is_empty());
}

/// Neither the words nor who calls it can be left out, and `cm run` no longer takes cards.
#[test]
fn a_motorcade_needs_the_owners_words_before_anything_starts() {
    let rig = Rig::new();
    let api = rig.basic(vec![]).serve();
    let loop_flags = [
        "--every",
        "1",
        "--key",
        "tokens/signing.pem",
        "--lanes",
        "lanes.toml",
        "--settings",
        "settings.toml",
        "--card",
        "A",
    ];
    for (args, why) in [
        (&["motorcade"][..], "--word <WORDS>"),
        (
            &["motorcade", "--repo", "invalid", "--word", WORDS],
            "--repo needs owner/name",
        ),
        (&["motorcade", "--word", ""], "give what the owner said"),
        (
            &["motorcade", "--word", " \n\t"],
            "give what the owner said",
        ),
        (
            &["motorcade", "--repo", "o/r", "--word", " \n\t"],
            "give what the owner said",
        ),
        (&["run", "--loop"], "cm motorcade --card <CARD> --word"),
    ] {
        let out = rig.cmd(&api).args(args).args(loop_flags).output().unwrap();
        let err = text(&out).1;
        assert_eq!(out.status.code(), Some(2), "{err}");
        assert!(err.contains(why), "{err}");
        if args[0] == "run" {
            let line = err.lines().next().unwrap();
            assert!(
                line.contains(why) && line.contains("only the owner calls one"),
                "{err}"
            );
        }
    }
    assert!(api.requests().is_empty());
    assert!(!rig.path("state").exists());
}

#[test]
fn the_help_says_who_calls_a_motorcade_and_how_a_loop_drains() {
    let help = |command: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_cm"))
            .args([command, "--help"])
            .output();
        let words = text(&out.unwrap()).0;
        words.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    for command in ["board", "why"] {
        let page = help(command);
        assert!(
            page.contains("local motorcade") && page.contains("machine and login"),
            "{page}"
        );
    }
    let motorcade = help("motorcade");
    for said in [
        "Only the owner calls one.",
        "By default the hold covers the whole epoch.",
        "With --repo, that family gets first use of free slots.",
        "cm motorcade --repo example/widgets --card patch --word",
        "Work that is already running finishes.",
        "cm motorcade --card topic-1 --card topic-2 --word",
    ] {
        assert!(motorcade.contains(said), "{said}: {motorcade}");
    }
    let drain = "SIGTERM: starts nothing new, sees running work through, then exits; that can \
                 take an hour or more. A second SIGTERM, or Ctrl-C, exits now and leaves the work \
                 running with nobody renewing its tokens.";
    for page in [motorcade, help("run")] {
        assert!(page.contains(drain), "{page}");
    }
}

fn read(rig: &Rig, api: &StandIn, epoch: &str, args: &[&str]) -> String {
    let output = rig
        .without_epoch(api, Path::new(env!("CARGO_BIN_EXE_cm")))
        .args(["--epoch", epoch])
        .args(args)
        .output()
        .unwrap();
    let (stdout, stderr) = text(&output);
    assert!(output.status.success(), "{args:?}: {stderr}");
    assert!(!stdout.contains(WORDS), "{stdout}");
    stdout
}

fn data(rig: &Rig, api: &StandIn, args: &[&str]) -> Value {
    let args = [args, &["--json"]].concat();
    serde_json::from_str(&read(rig, api, "demo", &args)).unwrap()
}

// The readers get a separate request log so a write or an extra card read is visible.
fn start_views(full: bool) -> StandIn {
    start_views_with_parent(full, None)
}

fn start_views_with_parent(full: bool, next_parent: Option<&str>) -> StandIn {
    let mut views = Vec::new();
    for id in [
        "a", "bug", "child", "front", "next", "change", "busy", "lost", "later", "retry",
    ] {
        let mut view = expired_view(&json!("running"), 4_000_000_000);
        view["line"] = card(id, "build");
        if matches!(id, "busy" | "retry") {
            view["line"]["state"] = json!("working");
        } else {
            view["detail"]["standing"] = json!({"kind":"planned"});
        }
        match id {
            "a" | "change" => {
                let gate = if id == "a" { "own" } else { "land" };
                view["line"]["state"] = json!("submitted");
                view["line"]["waits_on"] = json!([{"card":gate, "lane":"ship"}]);
                view["detail"]["submissions"] = json!(1);
                view["detail"]["standing"] =
                    json!({"kind":"submitted","stage":2,"submission":{"adopts":[]}});
                let mut gate: Value = serde_json::from_str(&ship::gate(gate).1).unwrap();
                gate["line"]["subject"] = json!(id);
                views.push(gate);
            }
            "bug" => {
                view["line"]["subject"] = json!("A");
                view["detail"]["role"] =
                    json!({"kind":"bug","why":"fault","filed":{"kind":"fault","body":"ab12"}});
            }
            "child" => view["line"]["parent"] = json!("BUG"),
            "next" if let Some(parent) = next_parent => view["line"]["parent"] = json!(parent),
            "retry" => view["detail"]["standing"]["lease_until"] = json!(1),
            "lost" => view["line"]["parent"] = json!("absent"),
            "later" => {
                view["line"]["outside"] = json!([{"after":"2099-01-01T00:00:00Z","met":false}])
            }
            _ => {}
        }
        views.push(view);
    }
    let rows = [
        ("front", Value::Null),
        ("next", Value::Null),
        ("a", json!({"kind":"submitted"})),
        ("change", json!({"kind":"submitted"})),
        ("busy", json!({"kind":"leased"})),
        ("later", json!({"kind":"outside"})),
        ("lost", Value::Null),
        ("child", Value::Null),
        ("retry", Value::Null),
    ];
    let mut build: Value =
        serde_json::from_str(&queue("build", &rows.each_ref().map(|(id, _)| *id))).unwrap();
    for (row, (id, hold)) in build["cards"].as_array_mut().unwrap().iter_mut().zip(rows) {
        let view = views.iter_mut().find(|v| v["line"]["card"] == id).unwrap();
        view["detail"]["seat"] = row["seat"].clone();
        if !hold.is_null() {
            row["claimable"] = json!(false);
            row["hold"] = hold;
        }
    }
    let mut ship: Value = serde_json::from_str(&queue("ship", &["land", "own"])).unwrap();
    if full {
        for lane in [&mut build, &mut ship] {
            for row in lane["cards"].as_array_mut().unwrap() {
                if row["claimable"] == true {
                    row["claimable"] = json!(false);
                    row["hold"] = json!({"kind":"full"});
                }
            }
        }
    }
    StandIn::start(move |req, _| {
        assert_eq!(req.method, "GET");
        if board_read(req) {
            return live(json!(views.iter().map(|v| &v["line"]).collect::<Vec<_>>()));
        }
        let path = req.path.as_str();
        if path.ends_with("/ended") {
            return (200, json!({"cards":[{"card":"old","lane":"build","state":"shipped","archived_at":300}],"left_out":0}).to_string());
        }
        if path.ends_with("/build/queue") {
            return (200, build.to_string());
        }
        if path.ends_with("/ship/queue") {
            return (200, ship.to_string());
        }
        if path == "/health" {
            return health("0.2.11");
        }
        if let Some(link) = path.strip_prefix("/v1/epochs/demo/cards/link-") {
            let n: usize = link.parse().unwrap();
            let mut view = expired_view(&json!("past"), 1);
            view["line"] = card(&format!("link-{n}"), "build");
            view["line"]["parent"] = if n == 1 {
                json!("B")
            } else {
                json!(format!("link-{}", n - 1))
            };
            return (200, view.to_string());
        }
        for view in &views {
            if path.ends_with(&format!(
                "/cards/{}",
                view["line"]["card"].as_str().unwrap()
            )) {
                return (200, view.to_string());
            }
        }
        (404, problem("no_such_card", path))
    })
}

fn waiting_motorcade(rig: &Rig) -> StandIn {
    let state = rig.basic(vec![lane("build", &["A", "B"], 0, 0)]);
    serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([card("A", "build"), card("B", "build")])),
        _ => state.answer(req),
    })
}

#[test]
fn why_keeps_full_visible_without_promising_a_start_when_a_slot_opens() {
    let rig = Rig::new();
    let api = start_views(true);
    let runner = waiting_motorcade(&rig);
    let holder = named(&rig, &runner);
    calls(&runner, BOARD, 1);
    let held = "wait for the local motorcade to end";
    for (query, target, membership, advice) in [
        ("next", "next", "held", held),
        ("retry", "retry", "held", held),
        ("change", "land", "held", held),
        ("land", "land", "held", held),
        ("lost", "lost", "unknown", "check the local motorcade"),
    ] {
        let args = ["why", query];
        let answer = data(&rig, &api, &args);
        assert_eq!(answer["local_motorcade"]["starts"][target], membership);
        let step = answer["steps"].as_array().unwrap().last().unwrap();
        assert_eq!(step["queue"]["held"]["kind"], "full");
        let next = answer["next"].as_str().unwrap();
        assert!(
            next.starts_with(advice) && next.contains(target),
            "{answer}"
        );
        let text = read(&rig, &api, "demo", &args);
        assert!(text.contains("held: full") && text.contains(next), "{text}");
        assert!(!text.contains("free a slot"), "{text}");
    }
    let ordinary = "wait for a script to free a slot on ship";
    assert_eq!(
        data(&rig, &api, &["why", "busy"])["next"],
        "wait for the builder on busy (build)"
    );
    assert_eq!(data(&rig, &api, &["why", "own"])["next"], ordinary);
    holder.stop();
    assert_eq!(data(&rig, &api, &["why", "land"])["next"], ordinary);
}

#[test]
fn board_and_why_explain_only_new_starts_outside_the_local_motorcade() {
    let rig = Rig::new();
    token(&rig.path("tokens"), "other", "read", None);
    tool(&rig.path("bin"), "gh", "touch \"$HOME/gh-called\"; exit 1");
    let api = start_views(false);
    let board = || data(&rig, &api, &["board"]);
    let why = |card| data(&rig, &api, &["why", card]);
    let ordinary = || {
        assert!(board().get("local_motorcade").is_none());
        assert!(
            why("next")["next"]
                .as_str()
                .unwrap()
                .contains("cm card first")
        );
        assert_eq!(why("land")["next"], "wait for the script on land (ship)");
    };
    ordinary();
    let dir = rig.path("state/cm/demo");
    assert!(!dir.exists());
    fs::create_dir_all(&dir).unwrap();
    let pass = fs::File::options()
        .create_new(true)
        .read(true)
        .write(true)
        .open(dir.join("passes.lock"))
        .unwrap();
    pass.lock_shared().unwrap();
    let runner = waiting_motorcade(&rig);
    let mut first = named(&rig, &runner);
    until(|| {
        fs::read_to_string(dir.join("named.lock"))
            .ok()?
            .contains(WORDS)
            .then_some(())
    });
    ordinary();
    assert!(runner.requests().is_empty());
    let reserved = UNIX_EPOCH.elapsed().unwrap().as_secs();
    until(|| (UNIX_EPOCH.elapsed().unwrap().as_secs() > reserved).then_some(()));
    drop(pass);
    calls(&runner, BOARD, 1);
    let pid = first.0.as_ref().unwrap().id();
    let before = api.requests().len();
    let live = board();
    let hold = &live["local_motorcade"];
    assert_eq!(hold["pid"], pid);
    assert_eq!(hold["roots"], json!(["A", "B"]));
    let since = hold["since"].as_str().unwrap();
    let began = pass_time(&format!("{PASS_LINE}{since}"));
    assert!(began > reserved && began <= UNIX_EPOCH.elapsed().unwrap().as_secs());
    assert_eq!(
        hold["starts"],
        json!({"front":"held","next":"held","land":"held","lost":"unknown","later":"held"})
    );
    let heading = format!("Local motorcade pid {pid} for A, B since {since}");
    for args in [
        &["board"][..],
        &["board", "--archived"],
        &["board", "--archived", "--all"],
    ] {
        let text = read(&rig, &api, "demo", args);
        assert!(text.contains(&heading), "{text}");
        assert!(text.contains("land ship planned, new start held"), "{text}");
        assert!(
            text.contains("busy build working\n")
                && text.contains("own ship planned\n")
                && text.contains("child build planned\n"),
            "{text}"
        );
        if args.len() > 1 {
            let history = data(&rig, &api, args);
            assert_eq!(history["board"], live);
            assert_eq!(history["ended"][0]["card"], "old");
            assert!(
                !text
                    .split_once("Finished cards:")
                    .unwrap()
                    .1
                    .contains("motorcade")
            );
        }
    }
    assert!(
        api.requests()[before..]
            .iter()
            .all(|r| board_read(r) || r.path.ends_with("/ended"))
    );
    for (query, target) in [("change", "land"), ("land", "land"), ("next", "next")] {
        let answer = why(query);
        let local = &answer["local_motorcade"];
        assert_eq!(local["pid"], pid);
        assert_eq!(local["since"], since);
        assert_eq!(local["starts"], json!({target:"held"}));
        let step = answer["steps"].as_array().unwrap().last().unwrap();
        assert!(step["queue"]["claimable"].is_object(), "{answer}");
        let next = answer["next"].as_str().unwrap();
        assert!(
            next.contains("motorcade") && next.contains(target),
            "{answer}"
        );
        let text = read(&rig, &api, "demo", &["why", query]);
        assert!(
            text.contains(&heading) && text.contains(next) && text.contains("claimable"),
            "{text}"
        );
        assert!(
            !text.contains("cm card first") && !text.contains("wait for the script"),
            "{text}"
        );
    }
    assert_eq!(why("a")["next"], "wait for the script on own (ship)");
    for card in ["own", "busy"] {
        assert_eq!(why(card)["local_motorcade"]["starts"], json!({}));
    }
    let child = |api: &StandIn, held: bool, expected: &str| {
        let args = ["why", "child"];
        let before = api.requests().len();
        let answer = data(&rig, api, &args);
        assert_eq!(
            answer["steps"][0]["queue"]["claimable"],
            json!({"count":3, "ahead":["front","next","lost"]})
        );
        if held {
            assert_eq!(answer["local_motorcade"]["starts"], json!({}));
        } else {
            assert!(answer.get("local_motorcade").is_none());
        }
        assert_eq!(answer["next"], expected);
        let after_json = api.requests().len();
        let text = read(&rig, api, "demo", &args);
        assert!(
            text.contains("3 claimable ahead\n  - front\n  - next\n  - lost\n"),
            "{text}"
        );
        assert_eq!(text.contains(&heading), held, "{text}");
        assert_eq!(text.lines().last().unwrap(), format!("next: {expected}"));
        let log = api.requests();
        for snapshot in [&log[before..after_json], &log[after_json..]] {
            let cards: Vec<_> = snapshot
                .iter()
                .filter_map(|r| r.path.strip_prefix("/v1/epochs/demo/cards/"))
                .collect();
            assert!(cards.len() <= 1 + 8, "{cards:?}");
            assert!(
                !cards
                    .iter()
                    .any(|id| matches!(*id, "front" | "next" | "lost")),
                "{cards:?}"
            );
        }
    };
    let preview = "cm card first --card child --dry-run --epoch demo";
    let wait = "wait for the builder on child (build)";
    child(&api, true, wait);
    child(&start_views_with_parent(false, Some("B")), true, preview);
    // Following child to its bug leaves seven reads for missing links to B.
    child(
        &start_views_with_parent(false, Some("link-7")),
        true,
        preview,
    );
    child(&start_views_with_parent(false, Some("link-8")), true, wait);
    assert_eq!(
        why("later")["next"],
        "wait until 2099-01-01T00:00:00Z for later"
    );
    assert_eq!(
        why("lost")["local_motorcade"]["starts"],
        json!({"lost":"unknown"})
    );
    for args in [&["board"][..], &["why", "land"]] {
        assert!(!read(&rig, &api, "other", args).contains("motorcade"));
    }
    // End the hold during a direct gate's subject read. The reader retries the snapshot.
    let before = requests(&api, "/cards/change").len();
    let release = api.hold(1, |r| r.path.ends_with("/cards/change"));
    let reading = Runner(Some(
        rig.cmd(&api)
            .args(["why", "land"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    calls(&api, "/cards/change", before + 1);
    first.0.as_mut().unwrap().kill().unwrap();
    assert!(!first.output().status.success());
    release.send(()).unwrap();
    let answer = text(&reading.finish()).0;
    assert!(
        answer.contains("wait for the script") && !answer.contains("motorcade"),
        "{answer}"
    );
    let record = dir.join("motorcade.json");
    assert!(record.exists());
    child(&api, false, preview);
    ordinary();
    until(|| (UNIX_EPOCH.elapsed().unwrap().as_secs() > began).then_some(()));
    let stale = fs::File::open(&record).unwrap();
    stale.lock_shared().unwrap();
    let second = rig.run_with_args(rig.cmd(&runner), "1", &["--card", "B"]);
    let second_pid = second.0.as_ref().unwrap().id();
    until(|| (board()["local_motorcade"]["pid"] == second_pid).then_some(()));
    let new = why("land");
    assert_eq!(new["local_motorcade"]["roots"], json!(["B"]));
    assert_ne!(new["local_motorcade"]["since"], since);
    let mut damaged: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    damaged["extra"] = json!(false);
    fs::write(&record, damaged.to_string()).unwrap();
    for report in [board(), why("land")] {
        let local = &report["local_motorcade"];
        assert!(
            local["error"].as_str().unwrap().contains("extra"),
            "{report}"
        );
        assert!(
            local.get("pid").is_none()
                && local.get("since").is_none()
                && local.get("roots").is_none()
        );
    }
    second.stop();
    ordinary();
    assert!(!rig.path("home/gh-called").exists());
}

/// The standing loop logs each motorcade it waits for, and goes on after the last.
#[test]
fn a_waiting_loop_quotes_each_motorcades_words_and_then_goes_on() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["A"], 0, 0)]);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([card("A", "build")])),
        _ => state.answer(req),
    });
    let words = "firedrill:\n  drop what you're doing";
    let first = rig.run_with_args(rig.cmd(&api), "1", &["--card", "A", "--card", "B"]);
    calls(&api, BOARD, 1);
    let standing = rig.basic(vec![lane("build", &["next"], 1, 0)]).serve();
    let runner = rig.run(&standing, "1");
    let mut heartbeat = until(|| rig.status()["waiting_at"].as_u64());
    let readers = start_views(false);
    let board = || data(&rig, &readers, &["board"])["local_motorcade"].clone();
    let hold = board();
    assert_eq!(hold["starts"]["land"], "held");
    assert!(hold["starts"].get("own").is_none());
    assert_eq!(hold["pid"], first.0.as_ref().unwrap().id());
    assert_eq!(hold["roots"], json!(["A", "B"]));
    let since = pass_time(&format!("{PASS_LINE}{}", hold["since"].as_str().unwrap()));
    assert!((rig.now..=heartbeat).contains(&since));
    // The standing loop refreshes waiting_at once a minute, independently of the holder.
    for _ in 0..2 {
        let began = Instant::now();
        while rig.status()["waiting_at"] == heartbeat {
            assert!(began.elapsed() < Duration::from_secs(60) + WAIT);
            thread::sleep(Duration::from_millis(250));
        }
        let next = rig.status()["waiting_at"].as_u64().unwrap();
        assert!(next > heartbeat);
        heartbeat = next;
        assert_eq!(board(), hold);
        let gate = data(&rig, &readers, &["why", "land"]);
        assert_eq!(gate["local_motorcade"]["since"], hold["since"]);
        assert_eq!(gate["local_motorcade"]["starts"]["land"], "held");
    }
    let refused = text(&named(&rig, &api).output()).1;
    assert!(
        refused.contains(&format!("called with \"{WORDS}\"")),
        "{refused}"
    );
    // As one that takes the epoch between two looks of the waiting loop would write it.
    let lock = rig.path("state/cm/demo/named.lock");
    let line = words.split_whitespace().collect::<Vec<_>>().join(" ");
    fs::write(
        lock,
        format!("the motorcade pid 2 for B, called with \"{line}\""),
    )
    .unwrap();
    thread::sleep(Duration::from_millis(1500));
    assert!(standing.requests().is_empty());
    let own = text(&first.stop()).1;
    let start = format!("cm run: motorcade for A, B, called with \"{WORDS}\"");
    assert_eq!(own.matches(&start).count(), 1, "{own}");
    calls(&standing, "/asks", 1);
    let log = text(&runner.stop()).1;
    let holding = "holding starts while a named run holds demo: the motorcade pid ";
    assert_eq!(log.matches(holding).count(), 2, "{log}");
    for (cards, said) in [("A, B", WORDS), ("B", line.as_str())] {
        let quoted = format!("for {cards}, called with \"{said}\"");
        assert!(log.contains(&quoted), "{quoted}: {log}");
    }
}

#[test]
fn a_refresh_cannot_drop_the_epoch_lock_between_named_passes() {
    let rig = Rig::new();
    let api = rig.basic(vec![]).serve();
    let out = rig
        .run_with_args(rig.cmd(&api), "1", &["--card", "A", "--refresh-from-brew"])
        .output();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    assert!(
        text(&out)
            .1
            .contains("unexpected argument '--refresh-from-brew'"),
        "{out:?}"
    );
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
        rig.path(&format!("trees.noindex/build/{id}/worker-ready"))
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

/// Without the settings' pause among the blockers, the run would wait for a start that never
/// comes, and hold the standing loop with it.
#[test]
fn lanes_paused_by_the_api_and_by_the_settings_end_the_hold() {
    let rig = Rig::new();
    rig.lane_table(
        &[
            ("build", "codex-exec", "model-a", "high"),
            ("quiet", "codex-exec", "model-a", "high"),
        ],
        &[],
    );
    rig.settings(&(default_harnesses() + "[lanes.quiet]\nceiling = 0\n"));
    let state = rig.basic(vec![lane("build", &[], 1, 0), lane("quiet", &["B"], 1, 0)]);
    let mut fault = card("repair", "disputes");
    fault["subject_lane"] = json!("BUILD");
    let mut paused = board(json!([{"lane":"build","paused":true}]));
    paused["cards"] = json!([card("A", "build"), card("B", "quiet"), fault]);
    let first = Cell::new(true);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD if first.replace(false) => (200, paused.to_string()),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert_eq!(requests(&api, BOARD).len(), 1, "{log}");
    let settings = "B quiet settings: paused by the settings: ceiling = 0 under [lanes.quiet]";
    for why in ["A", "paused", "repair", settings] {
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
fn live_wait_returns_reporting_to_the_standing_loop() {
    release_handoff("live", "go live");
}

#[test]
fn released_wait_returns_reporting_to_the_standing_loop() {
    release_handoff("released", "be released");
}

fn release_handoff(kind: &str, action: &str) {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &[], 1, 0)]);
    let mut a = card("A", "build");
    a["outside"] = json!([{(kind):"app","version":"1.2.3","met":false}]);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([a])),
        _ => state.answer(req),
    });
    let pause = api.hold(1, |req| req.path == BOARD);
    let holder = rig.run_with_args(rig.cmd(&api), "1", &["--card", "A"]);
    calls(&api, BOARD, 1);
    let ordinary = rig.basic(vec![]).serve();
    let runner = rig.run(&ordinary, "1");
    until(|| rig.status()["waiting_at"].as_u64());
    assert!(requests(&ordinary, FACTS).is_empty());
    pause.send(()).unwrap();

    let log = text(&holder.finish()).1;
    assert!(
        log.contains(&format!("A waits for app 1.2.3 to {action}")),
        "{log}"
    );
    for path in ["/starts", "/claims", FACTS] {
        assert!(requests(&api, path).is_empty(), "{path}: {log}");
    }
    assert_eq!(calls(&ordinary, FACTS, 2)[1].method, "PUT");
    runner.stop();
}

#[test]
fn release_wait_leaves_a_sibling_free_to_start_after_a_date() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["B"], 1, 0)]);
    let mut a = card("A", "build");
    a["outside"] = json!([{"live":"web","met":false}]);
    let mut child = card("child", "build");
    child["parent"] = json!("A");
    child["outside"] = json!([{"released":"lib","met":false}]);
    let first = Cell::new(true);
    let done = Cell::new(false);
    let api = serve(move |req| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            DEMAND if first.get() => {
                return (200, json!({"lanes":[lane("build", &[], 1, 0)]}).to_string());
            }
            BOARD if done.get() => return live(json!([a, child])),
            BOARD => {
                let mut b = card("B", "build");
                b["outside"] = if first.replace(false) {
                    json!([{"after":"2030-01-01T00:00:00Z","met":false}])
                } else {
                    json!([{"live":"app","met":true}])
                };
                return live(json!([a, child, b]));
            }
            p if p.ends_with("/asks") => done.set(true),
            _ => {}
        }
        state.answer(req)
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert_targets(&rig, &api, &["B"]);
    assert!(log.contains("A waits for web to go live"), "{log}");
    assert!(log.contains("child waits for lib to be released"), "{log}");
}

#[test]
fn repository_motorcade_reports_the_release_and_claims_the_card() {
    let rig = Rig::new();
    let (forge, repos) = release::idle_rows(&rig, 1);
    forge.published(&repos[0], "v1.0.0");
    let wanted = json!({"key":"publication","kind":"released","row":"tool-00","repo":repos[0],
        "version":"1.0.0","since":1,"answer":"unknown"});
    let view = repositories::filed(&rig, "root", "o/r");
    let state = rig.basic(vec![lane("build", &["root"], 1, 0)]);
    let met = Cell::new(false);
    let done = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            "/v1/epochs/demo/cards/root" => return (200, view.clone()),
            DEMAND if !met.get() => {
                return (200, json!({"lanes":[lane("build", &[], 1, 0)]}).to_string());
            }
            BOARD if !done.get() => {
                let mut root = card("root", "build");
                root["outside"] = json!([{"released":"tool-00","version":"1.0.0","met":met.get()}]);
                return live(json!([root]));
            }
            FACTS if req.method == "GET" => {
                let pass = json!({"lineage":"l-1","at":1,"pass":1,"wanted":[wanted]});
                return (200, pass.to_string());
            }
            FACTS if req.method == "PUT" => {
                let reading = &req.json()["readings"][0];
                met.set(reading["key"] == "publication" && reading["answer"] == "yes");
            }
            p if p.ends_with("/asks") => done.set(true),
            _ => {}
        }
        state.answer(req)
    });
    scoped(&rig, &api, "root").finish();
    assert_targets(&rig, &api, &["root"]);
}

#[test]
fn a_named_ship_with_no_queue_names_the_pull_and_releases_the_loop() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    let state = rig.basic(vec![lane("ship", &["gate"], 1, 0)]);
    ship::no_queue(&rig, &state.base);
    let parked = Cell::new(false);
    let api = serve(move |req| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            BOARD => {
                let mut gate = card("gate", "ship");
                gate["subject"] = json!("A");
                if parked.get() {
                    gate["outside"] = json!([{"pull":ship::PULL,"met":false}]);
                }
                return live(json!([gate]));
            }
            "/v1/epochs/demo/cards/gate" => return ship::gate("gate"),
            p if p.ends_with("/claims") => {
                return ship::ship_claim("gate", "gate", "o/r", &state.base);
            }
            p if p.ends_with("/notes") => return ship::noted("gate"),
            p if p.ends_with("/release") => parked.set(true),
            _ => {}
        }
        state.answer(req)
    });
    let log = text(&named(&rig, &api).finish()).1;
    let releases = requests(&api, "/release");
    assert_eq!(releases.len(), 1, "{log}");
    assert_eq!(releases[0].json()["until"], "pull");
    assert!(
        log.contains(&format!(
            "gate needs the maintainer to merge {}",
            ship::PULL
        )),
        "{log}"
    );
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(requests(&api, "/asks").is_empty(), "{log}");
    assert!(requests(&api, "/faults").is_empty(), "{log}");
}

/// The loop's ship worker judges a check in a repository with no merge queue: an accept that
/// names no merge.
#[test]
fn a_check_card_is_judged_on_the_ship_lane() {
    let rig = Rig::new();
    ship::configure(&rig, 6);
    ship::checkout_origin(&rig, "o/r.git");
    let state = rig.basic(vec![lane("ship", &["A~check~1"], 1, 0)]);
    let pull = json!({"id":"PR","state":"OPEN","mergeable":"MERGEABLE","baseRefName":"main",
        "headRefOid":state.base,"isMergeQueueEnabled":false,"mergeCommit":null,
        "mergeQueueEntry":null,"timelineItems":{"nodes":[]}});
    let pull = json!({"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":pull}}});
    let checks = json!([{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]);
    let gh = format!(
        "case \"$1 $2\" in\n'pr checks') echo '{checks}' ;;\n'api graphql') echo '{pull}' ;;\n*) echo '[[]]' ;;\nesac"
    );
    tool(&rig.path("bin"), "gh", &gh);
    let api = StandIn::start(move |req, _| {
        if req.path.contains("/cards/") {
            return ship::gate("A~check~1");
        }
        if req.path.ends_with("/claims") {
            let (status, reply) = ship::ship_claim("A~check~1", "check", "o/r", &state.base);
            let mut reply: Value = serde_json::from_str(&reply).unwrap();
            reply["card_kind"] = json!("check");
            return (status, reply.to_string());
        }
        if req.path.ends_with("/result") {
            let judged = json!({"kind":"judged","card":"A~check~1","verdict":"accept"});
            let written = json!({"repeated":false,"receipt":judged,"opened":[]});
            return (200, written.to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    let results = calls(&api, "/result", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(
        results[0].json(),
        json!({"kind":"verdict","verdict":"accept","findings":[]}),
        "{log}"
    );
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(requests(&api, "/faults").is_empty(), "{log}");
}

/// A named run says why a card on a script lane it doesn't run is blocked, and not that the
/// lane's settings are missing, which would start nothing.
#[test]
fn a_named_card_on_a_second_script_lane_says_what_to_change() {
    let rig = Rig::new();
    script_lane(&rig, "gates");
    let state = rig.basic(vec![lane("gates", &["A~check~1"], 1, 0)]);
    let mut gate = card("A~check~1", "gates");
    gate["subject"] = json!("A");
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([gate])),
        DEMAND => (200, state.demand.to_string()),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert!(
        log.contains("name ship as the lane of its gates") && !log.contains("missing [lanes"),
        "{log}"
    );
    assert!(requests(&api, "/starts").is_empty(), "{log}");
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

#[test]
fn recovered_target_is_exempt_from_stalls() {
    check_recovered_stall(false);
}

#[test]
fn recovered_target_is_exempt_from_stalls_during_board_outage() {
    check_recovered_stall(true);
}

fn check_recovered_stall(outage: bool) {
    let rig = Rig::new();
    let mut state = rig.basic(vec![lane("build", &["head", "A", "left"], 2, 1)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    state.events.push(start_event(2, "build", rig.now));
    create(&rig.path("logs/build"));
    fs::write(rig.path("logs/build/old-2.setup.card"), r#""a""#).unwrap();
    let api = StandIn::start(move |req, _| {
        if outage && req.path == BOARD {
            return (503, problem("store", "board unavailable"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    if !outage {
        calls(&api, "/asks", 1);
        assert_eq!(requests(&api, "/claims")[0].json()["card"], "head");
    }
    runner.stop();
    let stalls = requests(&api, "/stalls");
    assert_eq!(stalls.len(), 1);
    assert_eq!(
        stalls[0].json()["card"],
        if outage { "head" } else { "left" }
    );
}

#[test]
fn blocked_work_waits_only_for_a_live_lease() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &[], 1, 0), lane("other", &[], 1, 0)]);
    let mut paused = board(json!([{"lane":"build","paused":true}]));
    let mut a = card("A", "build");
    let mut b = card("B", "other");
    a["state"] = json!("working");
    b["state"] = json!("working");
    paused["cards"] = json!([a, b]);
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD if pass.get() < 2 => {
            pass.set(pass.get() + 1);
            (200, paused.to_string())
        }
        "/v1/epochs/demo/cards/A" | "/v1/epochs/demo/cards/B" => {
            let cut = req.path.ends_with("/B");
            let until = if cut || pass.get() < 2 {
                4_000_000_000
            } else {
                1
            };
            let mut view = expired_view(&json!("prior"), until);
            view["line"] = if cut { b.clone() } else { a.clone() };
            view["detail"]["standing"]["cut"] = json!(cut);
            (200, view.to_string())
        }
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert_eq!(requests(&api, BOARD).len(), 2, "{log}");
    assert!(
        log.contains("A build paused") && log.contains("B other settings"),
        "{log}"
    );
}

#[test]
fn unreadable_configuration_recovers_on_the_next_pass() {
    for file in [LANES, "settings.toml"] {
        let rig = Rig::new();
        let path = rig.path(file);
        let contents = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        let state = rig.basic(vec![lane("build", &["A"], 1, 0)]);
        let done = Cell::new(false);
        let api = serve(move |req| {
            match req.path.as_str() {
                "/health" => return health("0.2.11"),
                BOARD if !done.get() => {
                    if !path.exists() {
                        fs::write(&path, &contents).unwrap();
                    }
                    return live(json!([card("A", "build")]));
                }
                p if p.ends_with("/asks") => done.set(true),
                _ => {}
            }
            state.answer(req)
        });
        let log = text(&named(&rig, &api).finish()).1;
        assert!(log.contains(file), "{log}");
        assert_eq!(requests(&api, "/asks").len(), 1, "{log}");
        assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
        assert!(requests(&api, BOARD).len() >= 3, "{log}");
    }
}

#[test]
fn a_five_hour_ceiling_ends_a_named_wait() {
    let rig = Rig::new();
    fs::write(
        rig.path("home/gauge-codex.json"),
        r#"[{"usage":{"primary":{"windowMinutes":300,"usedPercent":100,"resetsAt":"bad"}}}]"#,
    )
    .unwrap();
    let state = rig.basic(vec![lane("build", &["A", "B"], 2, 0)]);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([card("A", "build"), card("B", "build")])),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    logging::has(&log, &["cm run: A ", "codex 5-hour gauge", "100%"]);
}

#[test]
fn a_named_wait_ends_only_when_every_listed_account_is_at_a_ceiling() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    rig.reads("one", r#"[{"usage":{"secondary":{"usedPercent":95}}}]"#);
    rig.reads("two", "bad JSON");
    let state = rig.basic(vec![lane("review", &["A", "B"], 2, 0)]);
    let gauge = rig.path("home/gauge-claude:two.json");
    let pass = Cell::new(0);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        DEMAND => {
            pass.set(pass.get() + 1);
            if pass.get() == 4 {
                let full = r#"[{"usage":{"primary":{"windowMinutes":300,"usedPercent":100}}}]"#;
                fs::write(&gauge, full).unwrap();
            }
            state.answer(req)
        }
        BOARD => live(json!([card("A", "review"), card("B", "review")])),
        _ => state.answer(req),
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    // Three passes with `two` only unread, then the matching pair that ends the wait.
    assert_eq!(requests(&api, BOARD).len(), 5, "{log}");
    logging::has(
        &log,
        &[
            "cm run: A held by claude:one weekly gauge: 95% weekly",
            "; claude:two 5-hour gauge: 100% 5-hour",
        ],
    );
}

#[test]
fn a_named_wait_ends_at_the_ceilings_even_for_an_account_its_vendor_refused() {
    let rig = Rig::new();
    rig.listing(&[("review", &["one", "two"])]);
    rig.reads("one", r#"[{"usage":{"secondary":{"usedPercent":95}}}]"#);
    gauges::refused_once_on(&rig, "two");
    let state = rig.basic(vec![]);
    let gauge = rig.path("home/gauge-claude:two.json");
    let busy = Cell::new(false);
    let api = serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        DEMAND => {
            let row = lane("review", &["A", "B"], u32::from(!busy.get()), 0);
            (200, json!({"lanes": [row]}).to_string())
        }
        BOARD => live(json!([card("A", "review"), card("B", "review")])),
        path => {
            if path.ends_with("/starts") {
                busy.set(true);
            } else if path.ends_with("/release") {
                let full = r#"[{"usage":{"secondary":{"usedPercent":100}}}]"#;
                fs::write(&gauge, full).unwrap();
                busy.set(false);
            }
            state.answer(req)
        }
    });
    api.on_quota(|req, _| {
        if req.method == "GET" {
            return (200, quota::accounts(&["claude:one", "claude:two"]));
        }
        let mut answer = quota::answer(req);
        if req.json()["logins"][1]["refused_at"].is_number() {
            answer["candidates"][1]["held_by"] = json!("weekly");
            answer["candidates"][1]["reason"] = json!("weekly gauge: 100% weekly");
        }
        (200, answer.to_string())
    });
    let log = text(&named(&rig, &api).finish()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(api.admissions().last().unwrap().json()["logins"][1]["refused_at"].is_number());
    logging::has(
        &log,
        &[
            "cm run: A held by claude:one weekly gauge: 95% weekly",
            "; claude:two weekly gauge: 100% weekly",
        ],
    );
}

#[test]
fn missing_provider_registration_or_folder_ends_named_work_after_a_transient_failure() {
    for registered in [false, true] {
        let rig = Rig::new();
        rig.configure(&[("review", "claude-print", "claude-model-a", "high")]);
        let state = rig.basic(vec![lane("review", &["A", "B"], 1, 0)]);
        let pass = Cell::new(0);
        let api = serve(move |req| match req.path.as_str() {
            "/health" => health("0.2.11"),
            BOARD => {
                pass.set(pass.get() + 1);
                if pass.get() > 4 {
                    return live(json!([]));
                }
                live(json!([card("A", "review"), card("B", "review")]))
            }
            _ => state.answer(req),
        });
        let reads = Cell::new(0);
        api.on_quota(move |req, _| {
            assert_eq!(req.method, "GET");
            let n = reads.replace(reads.get() + 1);
            if n < 4 {
                // Two passes, each with a retry.
                return (503, problem("unavailable", "accounts offline"));
            }
            (
                200,
                quota::accounts(if registered { &["claude:example"] } else { &[] }),
            )
        });
        let log = text(&named(&rig, &api).finish()).1;
        assert!(requests(&api, "/starts").is_empty(), "{log}");
        assert_eq!(requests(&api, BOARD).len(), 4, "{log}");
        let why = if registered {
            "no registered Claude login here"
        } else {
            "cm quota account add"
        };
        for card in ["A", "B"] {
            logging::has(&log, &[&format!("cm run: {card} "), why]);
        }
    }
}

pub(super) fn scoped(rig: &Rig, api: &StandIn, root: &str) -> Runner {
    let mut command = rig.cmd(api);
    command.env("CM_TEST_EVERY_MS", "150");
    rig.run_with_args(command, "1", &["--card", root, "--repo", "o/r"])
}

#[test]
fn repository_roots_must_match_their_registered_files_before_demand() {
    let rig = Rig::new();
    let good = repositories::filed(&rig, "good", "O/R");
    let other = repositories::filed(&rig, "other", "o/else");
    let mut bad: Value = serde_json::from_str(&repositories::filed(&rig, "broken", "o/r")).unwrap();
    bad["detail"]["role"]["file"]["hash"] = json!("00");
    fs::write(
        rig.path("cards/work/demo/other.md"),
        "+++\nrepo = 'o/r'\n+++\n",
    )
    .unwrap();
    fs::write(
        rig.path("cards/work/demo/good.md"),
        "+++\nrepo = 'o/else'\n+++\n",
    )
    .unwrap();
    let mut bug = adjudicate::yield_view("bug");
    bug["line"]["subject"] = json!("gate");
    let mut gate: Value = serde_json::from_str(&ship::gate("gate").1).unwrap();
    gate["line"]["subject"] = json!("good");
    let state = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/health" => health("0.2.11"),
        "/v1/epochs/demo/cards/good" => (200, good.clone()),
        "/v1/epochs/demo/cards/other" => (200, other.clone()),
        "/v1/epochs/demo/cards/broken" => (200, bad.to_string()),
        "/v1/epochs/demo/cards/bug" => (200, bug.to_string()),
        "/v1/epochs/demo/cards/gate" => (200, gate.to_string()),
        _ => state.answer(req),
    });
    let pause = api.hold(1, |r| r.path.ends_with("/cards/other"));
    let wrong = scoped(&rig, &api, "other");
    calls(&api, "/cards/other", 1);
    let ordinary = rig.basic(vec![lane("build", &["next"], 1, 0)]).serve();
    let runner = rig.run(&ordinary, "1");
    until(|| rig.status()["waiting_at"].as_u64());
    assert!(ordinary.requests().is_empty());
    pause.send(()).unwrap();
    let wrong = wrong.output();
    assert!(!wrong.status.success());
    assert!(
        text(&wrong)
            .1
            .contains("--card other is registered in o/else, outside --repo o/r")
    );
    calls(&ordinary, "/asks", 1);
    runner.stop();

    let unreadable = scoped(&rig, &api, "broken").output();
    assert!(!unreadable.status.success());
    assert!(text(&unreadable).1.contains("registered hash 00"));

    let mixed = rig
        .run_with_args(
            rig.cmd(&api),
            "1",
            &[
                "--card", "good", "--card", "other", "--card", "broken", "--repo", "o/r",
            ],
        )
        .output();
    assert!(!mixed.status.success());
    let log = text(&mixed).1;
    for why in [
        "--card other is registered in o/else",
        "cannot verify --card broken",
        "registered hash 00",
    ] {
        assert!(log.contains(why), "{log}");
    }
    assert!(requests(&api, DEMAND).is_empty());
    assert!(requests(&api, "/starts").is_empty());
    rig.run_with_args(
        rig.cmd(&api),
        "1",
        &["--card", "bug", "--card", "good", "--repo", "o/r"],
    )
    .finish();
    assert_eq!(requests(&api, DEMAND).len(), 1);
}

#[test]
fn repository_priority_and_handoff_after_completion_or_blocking() {
    for slots in [1, 2] {
        let rig = Rig::new();
        rig.github("o/free", "origin.git");
        fs::write(rig.path("home/hold-worker"), "").unwrap();
        let views = [("front", "o/r"), ("next", "o/free"), ("child", "o/r")]
            .map(|(id, repo)| (id, repositories::filed(&rig, id, repo)));
        fs::write(
            rig.path("cards/work/demo/child.md"),
            "+++\nrepo = 'o/free'\n+++\n",
        )
        .unwrap();
        let state = rig.basic(vec![]);
        let now = rig.now;
        let events = RefCell::new(state.events.clone());
        let done = rig.path("home/done");
        let api = StandIn::start(move |req, _| {
            let mut rows = vec![card("front", "build"), card("next", "build")];
            match req.path.as_str() {
                "/health" => return health("0.2.11"),
                DEMAND => {
                    let started = state.starts.borrow().get("build").map_or(0, BTreeSet::len);
                    // The family's slot comes back. The other launch is still
                    // pending behind front and must keep its own reservation.
                    let (cards, pending) = if done.exists() {
                        (&["front", "next"][..], started - 1)
                    } else {
                        (&["front", "next", "child"][..], started)
                    };
                    let row = lane("build", cards, slots, pending as u32);
                    return (200, json!({"lanes":[row]}).to_string());
                }
                _ if events_read(req) => {
                    let mut events = events.borrow_mut();
                    if done.exists() && events.len() == slots as usize + 1 {
                        let seq = events.len() as u64 + 1;
                        let claim =
                            claim_event(seq, "build", now, &events[1]["launch"], "child", 1);
                        events.extend([claim, release_event(seq + 1, now, "child", 1)]);
                    }
                    return (
                        200,
                        json!({"lineage":"l-1","page":"all","entries":*events}).to_string(),
                    );
                }
                p if p.ends_with("/starts") => {
                    let mut events = events.borrow_mut();
                    let mut start = start_event(events.len() as u64 + 1, "build", now);
                    start["launch"] = req.json()["launch"].clone();
                    events.push(start);
                }
                BOARD => {
                    if !done.exists() {
                        rows.push(card("child", "build"));
                    } else if slots == 2 {
                        rows.push(card("child", "unconfigured"));
                    }
                    return live(json!(rows));
                }
                p if p.ends_with("/claims") => {
                    let mut reply = claimed(req, &state.base);
                    if reply["card"] == "next" {
                        reply["target"]["repository"] = json!("o/free");
                    }
                    return (200, reply.to_string());
                }
                path => {
                    for (id, view) in &views {
                        if path.ends_with(&format!("/cards/{id}")) {
                            return (200, view.clone());
                        }
                    }
                }
            }
            state.answer(req)
        });
        let pending = api.hold(1, |r| {
            r.path.ends_with("/claims") && r.json()["card"] == "next"
        });
        let holder = scoped(&rig, &api, "child");
        calls(&api, "/claims", slots as usize);
        let runner = rig.run(&api, "1");
        until(|| rig.status()["waiting_at"].as_u64());
        calls(&api, BOARD, 3);
        assert_eq!(requests(&api, "/starts").len(), slots as usize);
        let refused = named(&rig, &api).output();
        assert!(!refused.status.success());
        let quoted = format!("for child in o/r, called with \"{WORDS}\"");
        assert!(text(&refused).1.contains(&quoted));
        let readers = start_views(false);
        let board = data(&rig, &readers, &["board"]);
        assert_eq!(readers.requests().len(), 1);
        let hold = &board["local_motorcade"];
        assert_eq!(hold["repo"], "o/r");
        let plain = read(&rig, &readers, "demo", &["board"]);
        assert!(plain.contains("holds new starts in o/r"), "{plain}");
        for (id, answer, words) in [
            ("front", "held", "new start held"),
            ("next", "free", "outside the local motorcade"),
            ("child", "family", "first in line"),
            ("lost", "unknown", "membership unknown"),
        ] {
            let why = data(&rig, &readers, &["why", id]);
            assert_eq!(hold["starts"][id], answer, "{hold}");
            assert_eq!(why["local_motorcade"]["repo"], "o/r");
            assert_eq!(why["local_motorcade"]["starts"][id], answer, "{why}");
            let line = plain.lines().find(|line| line.starts_with(id)).unwrap();
            assert!(line.contains(words), "{line}");
            let text = read(&rig, &readers, "demo", &["why", id]);
            assert!(text.contains(words) && text.contains("in o/r"), "{text}");
        }
        assert!(hold["starts"].get("busy").is_none());
        assert!(plain.contains("busy build working\n"));
        assert_eq!(
            data(&rig, &readers, &["why", "busy"])["local_motorcade"]["starts"],
            json!({})
        );
        fs::write(rig.path("home/done"), "").unwrap();
        let log = text(&holder.finish()).1;
        assert!(log.contains(&quoted), "{log}");
        assert!(
            log.contains(if slots == 1 {
                "nothing live under child"
            } else {
                "child unconfigured settings"
            }),
            "{log}"
        );
        assert!(
            data(&rig, &readers, &["board"])
                .get("local_motorcade")
                .is_none()
        );
        let total = slots as usize + 1;
        calls(&api, "/starts", total);
        drain::more_passes(&api, 2);
        assert_eq!(requests(&api, "/starts").len(), total);
        if slots == 2 {
            pending.send(()).unwrap();
        }
        fs::write(rig.path("home/let-worker-finish"), "").unwrap();
        calls(&api, "/asks", total);
        let log = text(&runner.stop()).1;
        assert!(log.contains(&quoted), "{log}");
        let mut expected = vec!["child"];
        if slots == 2 {
            expected.push("next");
        }
        expected.push("front");
        assert_targets(&rig, &api, &expected);
    }
}

fn assert_targets(rig: &Rig, api: &StandIn, expected: &[&str]) {
    let starts = requests(api, "/starts");
    let claims = requests(api, "/claims");
    assert_eq!(starts.len(), expected.len());
    assert_eq!(claims.len(), starts.len());
    for (start, name) in starts.iter().zip(expected.iter().copied()) {
        let launch = start.json()["launch"].as_str().unwrap().to_owned();
        let target = rig.path(&format!("logs/build/{launch}.setup.card"));
        assert_eq!(
            fs::read_to_string(target).unwrap().trim(),
            json!(name).to_string()
        );
        assert!(
            claims
                .iter()
                .any(|req| req.json()["card"] == name && req.json()["launch"] == launch)
        );
    }
}

#[test]
fn repository_retries_missing_links_and_pins_without_claiming_through_a_parent() {
    let rig = Rig::new();
    let pins = [
        "root", "held", "parent", "unknown", "other", "pending", "free",
    ]
    .map(|id| {
        let repo = if matches!(id, "root" | "held") {
            "o/held"
        } else {
            "o/r"
        };
        (id, repositories::filed(&rig, id, repo))
    });
    let mut state = rig.basic(vec![]);
    state.events.push(start_event(2, "build", rig.now));
    create(&rig.path("logs/build"));
    fs::write(rig.path("logs/build/old-2.setup.card"), r#""pending""#).unwrap();
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            DEMAND => {
                pass.set(pass.get() + 1);
                // Both free parents would claim an earlier child. The pending
                // launch already owns a slot well behind them in the belt.
                let mut cards = vec!["held", "parent", "unknown", "other", "pending", "kid"];
                if pass.get() == 1 {
                    // Ahead of the ancestry gap, this claim cannot take kid.
                    cards.insert(5, "free");
                }
                let row = lane("build", &cards, if pass.get() <= 2 { 3 } else { 1 }, 1);
                return (200, json!({"lanes":[row]}).to_string());
            }
            BOARD => {
                let mut cards = vec![card("kid", "build")];
                cards[0]["parent"] = json!("missing");
                for (id, _) in &pins {
                    if *id == "root" {
                        continue;
                    }
                    let mut line = card(id, "build");
                    match *id {
                        "held" => line["parent"] = json!("parent"),
                        "unknown" => line["parent"] = json!("other"),
                        _ => {}
                    }
                    cards.push(line);
                }
                return live(json!(cards));
            }
            "/v1/epochs/demo/cards/missing" | "/v1/epochs/demo/cards/unknown"
                if pass.get() == 1 =>
            {
                return (404, problem("no_such_card", "unavailable this pass"));
            }
            "/v1/epochs/demo/cards/missing" => {
                let mut bug = adjudicate::yield_view("missing");
                bug["line"]["subject"] = json!("root");
                return (200, bug.to_string());
            }
            path => {
                for (id, view) in &pins {
                    if path.ends_with(&format!("/cards/{id}")) {
                        return (200, view.clone());
                    }
                }
            }
        }
        state.answer(req)
    });
    let runner = rig.run_with_args(rig.cmd(&api), "1", &["--card", "root", "--repo", "o/held"]);
    calls(&api, DEMAND, 3);
    calls(&api, "/asks", 3);
    let log = text(&runner.stop()).1;
    for why in [
        "cannot verify the ancestry of kid",
        "cannot verify the repository of unknown",
        "unavailable this pass",
    ] {
        assert!(log.contains(why), "{log}");
    }
    assert_eq!(requests(&api, "/cards/missing").len(), 2);
    assert_targets(&rig, &api, &["free", "kid", "unknown"]);
}

#[test]
fn repository_holder_runs_due_duties_once() {
    let (rig, _forge, head) = release::counted(1, &["card/demo/a"]);
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        r#"{settings}
[adjudicate]
skill = "skill.md"
[adjudicate.epochs.demo]
harness = "codex-exec"
model = "model-a"
effort = "high"
"#
    ));
    fs::write(rig.path("skill.md"), "Adjudicate the yield.").unwrap();
    tool(
        &rig.path("bin"),
        "harness",
        r#"cat > prompt-seen
cm moves --card a~bug~1 >> "$HOME/adjudications""#,
    );
    let pins = [("root", "o/r"), ("held", "o/r"), ("free", "o/free")]
        .map(|(id, repo)| (id, repositories::filed(&rig, id, repo)));
    let mut state = rig.basic(vec![lane("build", &["held"], 0, 0)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    state
        .events
        .extend((2..5).map(|seq| start_event(seq, "dead", rig.now - 601)));
    let first = Cell::new(true);
    let yielded = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        match req.path.as_str() {
            "/health" => return health("0.2.11"),
            "/hook" => return (200, "ok".into()),
            DEMAND if first.replace(false) => {
                let rows = [
                    lane("dead", &[], 1, 0),
                    lane("build", &["held", "free"], 0, 0),
                ];
                return (200, json!({"lanes":rows}).to_string());
            }
            BOARD => {
                return live(json!([
                    card("root", "build"),
                    card("held", "build"),
                    card("free", "build")
                ]));
            }
            "/v1/epochs/demo/yields" => {
                let yields = if yielded.replace(true) {
                    vec![]
                } else {
                    vec![adjudicate::yield_line(adjudicate::YIELD, 41)]
                };
                return (200, json!({"yields":yields}).to_string());
            }
            adjudicate::MOVES => {
                return (200, adjudicate::move_list(adjudicate::YIELD).to_string());
            }
            path => {
                if let Some(id @ ("a" | adjudicate::YIELD)) =
                    path.strip_prefix("/v1/epochs/demo/cards/")
                {
                    return (200, adjudicate::yield_view(id).to_string());
                }
                for (id, view) in &pins {
                    if path.ends_with(&format!("/cards/{id}")) {
                        return (200, view.clone());
                    }
                }
            }
        }
        state.answer(req)
    });
    fs::write(rig.path("hook-url"), format!("{}/hook\n", api.url)).unwrap();
    let pause = api.hold(1, |req| req.path == DEMAND);
    let holder = scoped(&rig, &api, "root");
    calls(&api, DEMAND, 1);
    let ordinary = rig.basic(vec![]).serve();
    let runner = rig.run(&ordinary, "1");
    until(|| rig.status()["waiting_at"].as_u64());
    pause.send(()).unwrap();
    calls(&api, DEMAND, 5);
    assert!(ordinary.requests().is_empty());
    let log = text(&holder.stop()).1;
    // The standing loop must see the dispatch even before the forge lists it.
    calls(&ordinary, DEMAND, 2);
    runner.stop();
    assert_eq!(requests(&api, ARCHIVE).len(), 1);
    for suffix in ["/faults", "/stalls", adjudicate::MOVES, "/starts", ARCHIVE] {
        assert!(requests(&ordinary, suffix).is_empty(), "{suffix}");
    }
    assert_eq!(requests(&api, "/dead/faults").len(), 1, "{log}");
    assert_eq!(requests(&api, "/stalls").len(), 1, "{log}");
    assert_eq!(requests(&api, "/stalls")[0].json()["card"], "free");
    assert_eq!(
        release::writes(&rig),
        [release::publish_dispatch(&head)],
        "{log}"
    );
    assert_eq!(requests(&api, adjudicate::MOVES).len(), 1, "{log}");
    let moves = fs::read_to_string(rig.path("home/adjudications")).unwrap();
    assert!(moves.contains("move escalate"), "{moves}");
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn repository_claim_cannot_cross_an_unreadable_bug_to_a_free_parent() {
    let rig = Rig::new();
    let pins = [
        ("root", "o/r"),
        ("kid", "o/r"),
        ("parent", "o/free"),
        ("other", "o/free"),
    ]
    .map(|(id, repo)| (id, repositories::filed(&rig, id, repo)));
    for receipt in [false, true] {
        let mut state = rig.basic(vec![lane("build", &["kid", "parent", "other"], 2, 0)]);
        if receipt {
            state
                .events
                .push(json!({"seq":2,"at":rig.now,"actor":"build","verb":"ask",
            "event":{"verb":"ask","card":"parent","generation":1,"reason":"blocked"},
            "receipt":{"kind":"asked","card":"parent","bug":"finished"},"opened":["finished"]}));
        }
        let pins = pins.clone();
        let api = StandIn::start(move |req, _| {
            match req.path.as_str() {
                "/health" => return health("0.2.11"),
                BOARD => {
                    let mut kid = card("kid", "build");
                    kid["parent"] = json!("finished");
                    return live(json!([
                        card("root", "build"),
                        kid,
                        card("parent", "build"),
                        card("other", "build")
                    ]));
                }
                "/v1/epochs/demo/cards/finished" => {
                    return (503, problem("store", "missing link"));
                }
                p if p.ends_with("/claims") => return (409, problem("nothing_claimable", "taken")),
                path => {
                    for (id, view) in &pins {
                        if path.ends_with(&format!("/cards/{id}")) {
                            return (200, view.clone());
                        }
                    }
                }
            }
            state.answer(req)
        });
        let runner = rig.run_with_args(rig.cmd(&api), "60", &["--card", "root", "--repo", "o/r"]);
        calls(&api, LOOP, 1);
        let log = text(&runner.stop()).1;
        assert!(log.contains("missing link"), "{log}");
        if receipt {
            assert_eq!(calls(&api, "/claims", 1)[0].json()["card"], "other");
        }
        assert_eq!(
            requests(&api, "/starts").len(),
            usize::from(receipt),
            "{log}"
        );
    }
}

#[test]
fn repository_refusals_keep_their_age_while_the_standing_loop_waits() {
    let rig = Rig::new();
    let pin = repositories::filed(&rig, "root", "o/r");
    let state = rig.basic(vec![lane("build", &["root"], 1, 0)]);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/health" => health("0.2.11"),
        "/v1/epochs/demo/cards/root" => (200, pin.clone()),
        BOARD => live(json!([card("root", "build")])),
        p if p.ends_with("/starts") => (409, problem("nothing_claimable", "try again")),
        _ => state.answer(req),
    });
    let holder = rig.run_with_args(
        blocked::at(&rig, &api, rig.now),
        "60",
        &["--card", "root", "--repo", "o/r"],
    );
    calls(&api, LOOP, 1);
    let runner = rig.run(&api, "1");
    until(|| rig.status()["waiting_at"].as_u64());
    blocked::wake(&rig, rig.now, "root", "build", "start");
    runner.stop();
    holder.stop();
}
