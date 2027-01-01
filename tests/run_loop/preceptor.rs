use super::*;
use common::telemetry::{attribute, collector, named, spans};

const FILE: &str = "+++\nrepo = 'o/r'\n+++\n\nOriginal text.\n";
const MARKER: &str = "sealed-marker";
const ANSWER: &str = r#"{"kind":"forecast","forecast":"sealed-marker","first_failure":"a","confidence":0.75,"falsifier":"b"}"#;
const READER: &str = r#"
if [ "$1" != model-b ]; then exec harness "$@"; fi
cat > "$HOME/seen"
mkdir target
echo build > target/output
echo "$PPID" > "$HOME/worker"
pwd >> "$HOME/starts"
test ! -d "$CM_TOKEN_DIR" && test -z "$OTEL_EXPORTER_OTLP_TRACES_ENDPOINT" || exit 3
echo sealed-marker >&2
echo '{"type":"thread.started","thread_id":"thread-z"}'
echo '{"type":"turn.completed","usage":{"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0},"result":"sealed-marker"}'
cp "$HOME/answer" .cm/result.json
touch "$HOME/ready"
for i in $(seq 1 400); do test -f "$HOME/hold" || break; sleep .05; done
if test -f "$HOME/fail"; then exit 1; fi
if test -f "$HOME/refused"; then echo '{"type":"turn.failed","error":{"message":"You\u0027ve hit your usage limit: sealed-marker"}}'; fi
"#;

fn configured(answer: &str, per_day: usize) -> Rig {
    let rig = Rig::new();
    tool(&rig.path("bin"), "reader", READER);
    fs::write(rig.path("home/answer"), answer).unwrap();
    fs::write(rig.path("prompt"), "Prompt.").unwrap();
    rig.settings(&format!("{}\n[preceptor]\nprompt='prompt'\nharness='codex-exec'\nmodel='model-b'\neffort='high'\nlanes=['build']\nper_day={per_day}", default_harnesses().replace("\"harness\"", "\"reader\"")));
    rig
}

fn serve(rig: &Rig, lane_work: bool, lose: bool) -> StandIn {
    serve_cards(rig, lane_work, lose, lose)
}

fn serve_cards(rig: &Rig, lane_work: bool, lose: bool, second: bool) -> StandIn {
    commit(
        &rig.path("work"),
        &[(".gitignore", "target/\n.cm/\n")],
        "Ignore builds and records",
    );
    let finished = rig.path("finished");
    let cards = rig.path("cards/work");
    let another = format!("{FILE}Second.\n");
    let rev = commit(&cards, &[("z.md", FILE), ("a.md", &another)], "register");
    commit(&cards, &[("z.md", "newer")], "edit");
    let file = json!({"reference":format!("card/z@{rev}"),"hash":sha256(FILE)});
    let mut state = rig.basic(if lane_work {
        vec![lane("build", &["other"], 1, 0)]
    } else {
        vec![]
    });
    let names = ["wrong", "busy", "released", "sealed", "z", "a"];
    state.events = names
        .iter()
        .enumerate()
        .map(|(i, name)| json!({"seq":i+1,"at":1,"actor":"t","verb":"create","opened":[name]}))
        .collect();
    let mut live = board(json!([]));
    let mut views = BTreeMap::new();
    for name in names.into_iter().rev() {
        if !second && name == "a" {
            continue;
        }
        let mut view = adjudicate::yield_view("a");
        view["line"]["card"] = json!(name);
        view["line"]["lane"] = json!(if name == "wrong" { "second" } else { "build" });
        view["detail"]["role"]["file"] = match name {
            "z" => file.clone(),
            "a" => json!({"reference":format!("card/a@{rev}"),"hash":sha256(&another)}),
            _ => json!({"reference":name, "hash":name}),
        };
        if name == "busy" {
            view["line"]["state"] = json!("working");
        }
        let claim = if name == "released" { name } else { "z~pre~1" };
        view["history"] = json!([{"verb":"claim","receipt":{"kind":"claimed","card":claim,"generation":1},"seq":8,"at":1,"actor":"t"},{"verb":"verdict","seq":9,"at":1,"actor":"hidden-verdict"}]);
        live["cards"]
            .as_array_mut()
            .unwrap()
            .push(view["line"].clone());
        views.insert(name, view);
    }
    let stored = RefCell::new(BTreeMap::new());
    let fail_run = Cell::new(lose);
    StandIn::start_with(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        let body = match path {
            BOARD => live.clone(),
            "/v1/epochs/demo/forecasts" => {
                let mut rows = vec![
                    json!({"card":"sealed","file":{"reference":"sealed","hash":"sealed"},"at":1,"seq":1}),
                ];
                rows.extend(stored.borrow().values().cloned());
                json!({"forecasts":rows})
            }
            "/v1/epochs/demo/cards/z/forecast" | "/v1/epochs/demo/cards/a/forecast" => {
                assert_eq!(req.method, "PUT");
                let card = path.rsplit('/').nth(1).unwrap();
                let pin = &views[card]["detail"]["role"]["file"];
                let receipt = json!({"card":card,"file":pin,"at":1,"seq":2});
                if stored
                    .borrow_mut()
                    .insert(card.to_owned(), receipt.clone())
                    .is_none()
                    && lose
                {
                    return Reply::Disconnect;
                }
                receipt
            }
            "/v1/epochs/demo/runs"
                if req.method == "POST"
                    && req.json()["stage"] == "preceptor"
                    && fail_run.replace(false) =>
            {
                return Reply::Disconnect;
            }
            _ if path.starts_with("/v1/epochs/demo/cards/") => {
                let mut view = views[path.rsplit('/').next().unwrap()].clone();
                if view["line"]["card"] == "z" && finished.exists() {
                    view["line"]["state"] = json!("cancelled");
                    view["detail"]["standing"] = json!({"kind":"cancelled"});
                }
                view
            }
            _ => return state.answer(req).into(),
        };
        (200, body.to_string()).into()
    })
}

fn passes(rig: &Rig, api: &StandIn) -> String {
    passes_with(rig, api, rig.cmd(api))
}

fn passes_with(rig: &Rig, api: &StandIn, mut cmd: Command) -> String {
    let n = requests(api, UNREGISTERED).len();
    // Cleanup starts before registration. Hold the second reply so no new sweep can start.
    let release = api.hold(2, |req| req.path == UNREGISTERED);
    cmd.env("CM_TEST_EVERY_MS", "250");
    let runner = rig.run_with(cmd, "1");
    calls(api, UNREGISTERED, n + 2);
    // A pending facts report can still hold passes.lock after the sweep finishes.
    cleanup::wait_for_lock(rig, "cleanup.lock");
    runner.interrupt();
    release.send(()).unwrap();
    text(&runner.finish()).1
}

#[test]
fn absent_table_adds_no_reads_or_starts() {
    let rig = Rig::new();
    let api = serve(&rig, false, false);
    passes(&rig, &api);
    for route in [BOARD, "/forecasts", "/forecast", "/runs", "/starts"] {
        assert!(requests(&api, route).is_empty(), "{route}");
    }
    assert!(api.admissions().is_empty());
    assert!(!rig.path("preceptor").exists());
}

#[test]
fn the_preceptor_retries_its_board_read_in_the_same_pass() {
    let rig = configured(ANSWER, 1);
    // With no lane demand only the preceptor needs the board.
    let state = rig.basic(vec![]);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path == BOARD && first.replace(false) {
            return (503, problem("store", "board offline"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, DEMAND).len(), 1);
    assert_eq!(requests(&api, BOARD).len(), 2, "{log}");
    logging::has(&log, &["board offline", "sending again"]);
    assert!(!log.contains("cm run: preceptor: the API failed"), "{log}");
}

fn reader_runs(api: &StandIn) -> impl Iterator<Item = Request> {
    requests(api, "/runs")
        .into_iter()
        .filter(|r| r.method == "POST" && r.json()["stage"] == "preceptor")
}

#[test]
fn one_blind_snapshot_survives_restart_and_lost_replies() {
    let rig = configured(ANSWER, 2);
    let api = serve(&rig, true, true);
    let collector = collector();
    let base = sh(&rig.path("work"), &["rev-parse", "HEAD"]);
    fs::write(rig.path("home/hold"), "").unwrap();
    let mut cmd = rig.cmd(&api);
    cmd.env(
        "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
        format!("{}/traces", collector.url),
    )
    .env("OTEL_EXPORTER_OTLP_TRACES_PROTOCOL", "http/json")
    .env("CM_PATIENCE_SECONDS", "0");
    let runner = rig.run_with(cmd, "1");
    calls(&api, "/asks", 1);
    until(|| rig.path("home/ready").exists().then_some(()));
    calls(&api, UNREGISTERED, 2);
    let log = text(&runner.stop()).1;
    let status = rig.status();
    assert_eq!(status["preceptor"]["active"]["card"], "z", "{log}");
    let launch = status["preceptor"]["active"]["launch"].as_str().unwrap();
    let dir = rig.path(&format!("preceptor/sessions/{launch}"));
    assert_eq!(
        fs::read_to_string(rig.path("home/seen")).unwrap(),
        format!("Prompt.\n\n{FILE}")
    );
    let later = commit(&rig.path("work"), &[("later", "later")], "later");
    assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), base);
    assert!(!sh(&dir, &["cat-file", "--batch-all-objects", "--batch-check"]).contains(&later));
    assert!(sh(&dir, &["remote"]).is_empty());
    assert_eq!(requests(&api, "/starts").len(), 1);
    let seen = api.requests();
    assert!(
        seen.iter()
            .position(|r| r.path.ends_with("/starts"))
            .unwrap()
            < seen
                .iter()
                .position(|r| r.path.ends_with("/forecasts"))
                .unwrap()
    );
    assert_eq!(api.admissions().len(), 2);
    let restarted = passes(&rig, &api);
    assert_eq!(api.admissions().len(), 2);
    assert!(dir.join("target/output").is_file());
    assert!(dir.join(".git").is_dir());
    rig.settings(
        &fs::read_to_string(rig.path("settings.toml"))
            .unwrap()
            .replace("per_day=2", "per_day=1"),
    );
    fs::remove_file(rig.path("home/hold")).unwrap();
    calls(&api, "/forecast", 1);
    wait_for_reader_exit(&rig, launch);
    let pending = rig.path(&format!("preceptor/sessions/{launch}.pending"));
    let retried = passes(&rig, &api);
    assert!(!pending.exists(), "{retried}");
    assert!(!dir.join("target").exists(), "{retried}");
    assert!(dir.join("source").is_file());
    assert!(sh(&dir, &["remote"]).is_empty());
    fs::write(rig.path("finished"), "").unwrap();
    // A sweep holding the exited reader's log must not make it look active again.
    let runner = rig.run_with(rig.git_wrapper(&api, cleanup::HOLD_ORIGIN), "1");
    until(|| rig.path("home/checks").exists().then_some(()));
    drain::more_passes(&api, 2);
    let status = rig.status();
    fs::write(rig.path("home/continue"), "").unwrap();
    until(|| (!dir.join(".git").exists()).then_some(()));
    let finished = text(&runner.stop()).1;
    assert_reclaimed(&rig, launch, &finished);
    assert_eq!(api.admissions().len(), 2);
    assert_eq!(status["preceptor"]["last_completed"]["cost_usd"], 2.0);
    assert!(status["preceptor"]["active"].is_null());
    assert_eq!(
        fs::read_to_string(rig.path("home/starts"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let seals = requests(&api, "/forecast");
    assert_eq!(seals.len(), 2);
    assert_eq!(seals[0].body, seals[1].body);
    for (i, seal) in seals.iter().enumerate() {
        let claims = adjudicate::claims(seal.header("authorization").unwrap());
        assert_eq!(
            claims["scopes"],
            if i == 0 {
                json!(["forecast:seal:epoch"])
            } else {
                crate::common::scopes("run")
            }
        );
    }
    assert_eq!(
        seals[0].json(),
        json!({"hash":sha256(FILE),"commit":base,"model":"model-b","effort":"high","session":"thread-z","forecast":serde_json::from_str::<Value>(ANSWER).unwrap()})
    );
    let runs: Vec<_> = reader_runs(&api).collect();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].body, runs[1].body);
    for run in runs {
        let claims = adjudicate::claims(run.header("authorization").unwrap());
        assert_eq!(claims["scopes"], json!(["run:record:lane"]));
        assert_eq!(claims["lane"], "preceptor");
        assert!(run.json()["record"].is_null());
        assert_eq!(run.json()["card"], "z");
    }
    for req in api
        .requests()
        .iter()
        .filter(|req| !req.path.ends_with("/forecast"))
    {
        assert!(!String::from_utf8_lossy(&req.body).contains(MARKER));
    }
    for text in [
        log,
        restarted,
        retried,
        finished,
        status.to_string(),
        fs::read_to_string(rig.path("state/cm/spend.jsonl")).unwrap(),
        fs::read_to_string(rig.path(&format!("preceptor/logs/{launch}.log"))).unwrap(),
    ] {
        assert!(!text.contains(MARKER));
    }
    let traces = spans(&collector, "/traces", MARKER);
    let span = named(&traces, "cm.preceptor");
    assert_eq!(attribute(span, "cm.card")["stringValue"], "z");
    assert_eq!(attribute(span, "cm.cost_usd")["doubleValue"], 2.0);
}

fn assert_reclaimed(rig: &Rig, launch: &str, log: &str) {
    let dir = rig.path(&format!("preceptor/sessions/{launch}"));
    assert!(!dir.join(".git").exists(), "{log}");
    assert!(!dir.join("source").exists());
    assert_eq!(
        fs::read_to_string(dir.join(".cm/result.json")).unwrap(),
        ANSWER
    );
    assert!(dir.join(".cm/packet.md").is_file());
    for suffix in ["log", "yield.json", "cost"] {
        assert!(
            rig.path(&format!("preceptor/logs/{launch}.{suffix}"))
                .is_file()
        );
    }
}

fn wait_for_reader_exit(rig: &Rig, launch: &str) {
    let log = fs::File::open(rig.path(&format!("preceptor/logs/{launch}.log"))).unwrap();
    until(|| match log.try_lock() {
        Ok(()) => Some(()),
        Err(fs::TryLockError::WouldBlock) => None,
        Err(fs::TryLockError::Error(error)) => panic!("{error}"),
    });
}

#[test]
fn restart_seals_after_worker_dies_waiting_for_run_reply() {
    let rig = configured(ANSWER, 1);
    let api = serve(&rig, false, false);
    let release = api.hold(1, |r| r.method == "POST" && r.path.ends_with("/runs"));
    let collector = collector();
    let traced = || {
        let mut cmd = rig.cmd(&api);
        common::telemetry::inherit(&mut cmd, Some(&collector));
        cmd
    };
    let runner = rig.run_with(traced(), "60");
    let run = calls(&api, "/runs", 1)[0].json();
    assert!(!text(&runner.stop()).1.contains(MARKER));
    assert!(requests(&api, "/forecast").is_empty());
    let pid = fs::read_to_string(rig.path("home/worker")).unwrap();
    assert!(
        Command::new("kill")
            .args(["-KILL", pid.trim()])
            .status()
            .unwrap()
            .success()
    );
    let launch = run["launch"].as_str().unwrap();
    wait_for_reader_exit(&rig, launch);
    drop(release);

    // Let cleanup run before delivery gets another chance.
    let pending = rig.path(&format!("preceptor/sessions/{launch}.pending"));
    let saved = fs::read(&pending).unwrap();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&default_harnesses());
    fs::write(rig.path("finished"), "").unwrap();
    let swept = passes_with(&rig, &api, traced());
    assert_reclaimed(&rig, launch, &swept);
    assert_eq!(fs::read(&pending).unwrap(), saved);
    assert!(requests(&api, "/forecast").is_empty());
    assert!(!rig.status().to_string().contains(MARKER));

    rig.settings(&settings);
    let delivered = passes_with(&rig, &api, traced());
    let seals = requests(&api, "/forecast");
    assert_eq!(seals.len(), 1);
    assert_eq!(seals[0].body, saved);
    assert!(!pending.exists());
    assert_eq!(seals[0].json()["forecast"]["forecast"], MARKER);
    assert_eq!(seals[0].json()["session"], "thread-z");
    assert_eq!(api.admissions().len(), 1);
    assert_eq!(requests(&api, "/runs")[1].json(), run);
    assert_eq!(rig.status()["preceptor"]["last_completed"]["cost_usd"], 2.0);
    for text in [
        swept,
        delivered,
        rig.status().to_string(),
        fs::read_to_string(rig.path(&format!("preceptor/logs/{launch}.log"))).unwrap(),
    ] {
        assert!(!text.contains(MARKER));
    }
    assert!(!spans(&collector, "/v1/traces", MARKER).is_empty());
}

#[test]
fn only_recorded_exited_readers_with_published_clean_work_are_reclaimed() {
    let rig = Rig::new();
    let api = serve(&rig, false, false);
    fs::write(rig.path("finished"), "").unwrap();
    let logs = rig.path("preceptor/logs");
    create(&logs);
    let tree = |name: &str| rig.path("preceptor/sessions").join(name);
    let untouched = ["other", "unrecorded", "locked", "no-log"];
    let kept = ["edit", "untracked", "private"];
    for name in untouched.into_iter().chain(kept).chain(["clean"]) {
        let dir = tree(name);
        create(&dir);
        sh(
            &dir,
            &["clone", "-q", rig.path("origin.git").to_str().unwrap(), "."],
        );
        sh(&dir, &["remote", "remove", "origin"]);
        create(&dir.join("target"));
        fs::write(dir.join("target/output"), "build").unwrap();
        if name != "unrecorded" {
            let epoch = if name == "other" { "elsewhere" } else { "demo" };
            let record = json!({"epoch":epoch, "card":"z", "at":rig.now});
            fs::write(logs.join(format!("{name}.yield.json")), record.to_string()).unwrap();
        }
        if name != "no-log" {
            fs::write(logs.join(format!("{name}.log")), "log").unwrap();
        }
    }
    let lock = fs::File::open(logs.join("locked.log")).unwrap();
    lock.try_lock().unwrap();
    fs::write(tree("edit/source"), "edit").unwrap();
    fs::write(tree("untracked/draft"), "draft").unwrap();
    let private = tree("private");
    sh(
        &private,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "only here",
        ],
    );
    let head = sh(&private, &["rev-parse", "HEAD"]);
    // Neither a reader-supplied origin nor a local URL rewrite can vouch for a private commit.
    sh(&private, &["remote", "add", "origin", "."]);
    sh(
        &private,
        &[
            "config",
            &format!("url.{}.insteadOf", private.display()),
            rig.path("origin.git").to_str().unwrap(),
        ],
    );
    let configure = |origin: &str| {
        rig.settings(&format!(
            "{}\n[repositories]\n'o/r'='{}'\n",
            default_harnesses(),
            rig.path(origin).display()
        ));
    };
    configure("missing.git");
    let offline = cleanup::pass(&rig, &api, 1);
    assert!(offline.contains("missing.git"), "{offline}");
    assert!(tree("clean/.git").is_dir());
    assert!(sh(&tree("clean"), &["remote"]).is_empty());
    for name in kept.into_iter().chain(["clean"]) {
        assert!(!tree(name).join("target").exists(), "{name}: {offline}");
    }
    configure("origin.git");
    let log = cleanup::pass(&rig, &api, 2);
    assert!(!tree("clean").exists(), "{log}");
    for reason in ["uncommitted changes", "untracked files", "not on origin"] {
        assert!(log.contains(reason), "{log}");
    }
    assert_eq!(fs::read_to_string(tree("edit/source")).unwrap(), "edit");
    assert_eq!(
        fs::read_to_string(tree("untracked/draft")).unwrap(),
        "draft"
    );
    assert_eq!(sh(&private, &["rev-parse", "HEAD"]), head);
    for name in untouched {
        assert!(tree(name).join("target/output").is_file(), "{name}: {log}");
    }
}

#[test]
fn consecutive_readers_keep_the_last_cost_visible_during_the_next_session() {
    let rig = configured(ANSWER, 2);
    let api = serve_cards(&rig, false, false, true);
    let first = api.hold(1, |r| r.path.ends_with("/cards/z/forecast"));
    let runner = rig.run(&api, "1");
    calls(&api, "/cards/z/forecast", 1);
    fs::remove_file(rig.path("home/ready")).unwrap();
    fs::write(rig.path("home/hold"), "").unwrap();
    first.send(()).unwrap();
    until(|| rig.path("home/ready").exists().then_some(()));
    runner.stop();
    let started = rig.status();
    passes(&rig, &api);
    let restarted = rig.status();
    fs::remove_file(rig.path("home/hold")).unwrap();
    calls(&api, "/cards/a/forecast", 1);
    for status in [started, restarted] {
        let reader = &status["preceptor"];
        assert_eq!(reader["last_completed"]["card"], "z", "{reader}");
        assert_eq!(reader["last_completed"]["cost_usd"], 2.0);
        assert_eq!(reader["active"]["card"], "a");
        assert!(!status.to_string().contains(MARKER));
    }
    passes(&rig, &api);
    assert_eq!(rig.status()["preceptor"]["last_completed"]["card"], "a");
    assert_eq!(api.admissions().len(), 2);
}

#[test]
fn failed_invalid_and_timed_out_readers_spend_the_start_without_sealing() {
    for case in ["fail", "refused", "bad", "range", "timeout"] {
        eprintln!("reader case: {case}");
        let rig = configured(
            &match case {
                "bad" => r#"{"kind":"abstain","sealed-marker":1}"#.to_owned(),
                "range" => ANSWER.replace("0.75", "1.5"),
                _ => ANSWER.to_owned(),
            },
            3,
        );
        let api = serve(&rig, true, false);
        let hold = rig.path("home/hold");
        let cutoff = rig.path("home/cutoff");
        fs::write(&hold, "").unwrap();
        let mut cmd = rig.cmd(&api);
        if case == "timeout" {
            cmd.env("CM_TEST_LEASE_CUTOFF", &cutoff)
                .env("CM_TEST_GRACE_MS", "100");
        } else {
            fs::write(rig.path(&format!("home/{case}")), "").unwrap();
        }
        let runner = rig.run_with(cmd, "1");
        calls(&api, "/asks", 1);
        until(|| rig.path("home/ready").exists().then_some(()));

        // Keep both loops out of the window between the POST and its acknowledgement.
        assert!(!text(&runner.stop()).1.contains(MARKER));
        if case == "timeout" {
            // Both workers inherit the cutoff. The ordinary harness has finished.
            fs::write(cutoff, "").unwrap();
        } else {
            fs::remove_file(hold).unwrap();
        }
        let run = until(|| reader_runs(&api).next()).json();
        let launch = run["launch"].as_str().unwrap();
        wait_for_reader_exit(&rig, launch);

        let restarted = passes(&rig, &api);
        assert!(!restarted.contains(MARKER));
        let dir = rig.path(&format!("preceptor/sessions/{launch}"));
        assert!(!dir.join("target").exists(), "{case}: {restarted}");
        assert!(dir.join("source").is_file());
        if case == "fail" {
            fs::write(rig.path("finished"), "").unwrap();
            let finished = passes(&rig, &api);
            assert_reclaimed(&rig, launch, &finished);
            assert_eq!(rig.status()["preceptor"]["last_completed"]["cost_usd"], 2.0);
            // Even when the board offers the card again, the start still counts.
            fs::remove_file(rig.path("finished")).unwrap();
            assert!(!passes(&rig, &api).contains(MARKER));
        }
        assert_eq!(api.admissions().len(), 2, "{case}");
        assert!(requests(&api, "/forecast").is_empty(), "{case}");
        assert_eq!(requests(&api, "/starts").len(), 1, "{case}");
        let starts = fs::read_to_string(rig.path("home/starts")).unwrap();
        assert_eq!(starts.lines().count(), 1, "{case}");
        let ids: Vec<_> = reader_runs(&api)
            .map(|r| {
                let body = r.json();
                (body["launch"].clone(), body["id"].clone())
            })
            .collect();
        assert_eq!(ids.len(), 1, "{case}: (launch, run) pairs {ids:?}");
        let status = rig.status();
        assert!(!status.to_string().contains(MARKER));
        assert_eq!(
            status["preceptor"]["last_completed"]["launch"], launch,
            "{case}"
        );
        let log = fs::read_to_string(rig.path(&format!("preceptor/logs/{launch}.log"))).unwrap();
        assert!(!log.contains(MARKER));
        let expected = match case {
            "bad" => "invalid result",
            "range" => "confidence from 0 to 1",
            "refused" => "exit status: 0",
            "timeout" => "stopped after",
            _ => "exit status: 1",
        };
        assert!(
            log.contains(expected),
            "{case}: expected {expected} for {launch}"
        );
    }
}

#[test]
fn a_quota_hold_after_lane_admission_costs_no_reader_start() {
    let rig = configured(ANSWER, 1);
    let api = serve(&rig, true, false);
    api.on_quota(|req, n| quota::after_grant(req, n, true));
    // Registration follows the reader decision. Keep the next pass from asking again.
    let release = api.hold(1, |req| req.path == UNREGISTERED);
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 1);
    calls(&api, UNREGISTERED, 1);
    runner.interrupt();
    release.send(()).unwrap();
    runner.finish();
    assert_eq!(api.admissions().len(), 2);
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert!(!rig.path("home/starts").exists());
}

#[test]
fn claude_abstention_is_sealed_once_with_capacity_left() {
    let rig = configured(r#"{"kind":"abstain"}"#, 3);
    create(&rig.path("home/.claude-blue"));
    rig.settings(
        &fs::read_to_string(rig.path("settings.toml"))
            .unwrap()
            .replace("harness='codex-exec'", "harness='claude-print'")
            .replace("model='model-b'", "model='claude-model-b'"),
    );
    tool(
        &rig.path("bin"),
        "reader",
        r#"
cat >/dev/null
cp "$HOME/answer" .cm/result.json
echo sealed-marker >&2
echo '{"type":"result","session_id":"abc","result":"sealed-marker","total_cost_usd":0.5,"usage":{"input_tokens":10,"cache_creation_input_tokens":3,"cache_read_input_tokens":8,"output_tokens":4}}'
"#,
    );
    let api = serve(&rig, false, false);
    let runner = rig.run(&api, "1");
    let seal = calls(&api, "/forecast", 1)[0].json();
    runner.stop();
    assert_eq!(seal["forecast"], json!({"kind":"abstain"}));
    assert_eq!(seal["session"], "abc");
    let run = requests(&api, "/runs")[0].json();
    let launch = run["launch"].as_str().unwrap();
    wait_for_reader_exit(&rig, launch);
    fs::write(rig.path("finished"), "").unwrap();
    let log = passes(&rig, &api);
    assert!(
        !rig.path(&format!("preceptor/sessions/{launch}/.git"))
            .exists(),
        "{log}"
    );
    assert_eq!(api.admissions().len(), 1);
    assert!(!run.to_string().contains(MARKER));
    assert_eq!(rig.status()["preceptor"]["last_completed"]["cost_usd"], 0.5);
}

#[test]
fn list_pages_receipts_and_pairs_only_revealed_rows_with_their_end() {
    let rig = Rig::new();
    let api = StandIn::start(|req, _| {
        let body = match req.path.as_str() {
            "/v1/epochs/demo/forecasts" => {
                json!({"forecasts":[{"card":"live","file":{"reference":"live","hash":"x"},"at":1,"seq":1}],"next":7})
            }
            "/v1/epochs/demo/forecasts?after=7" => {
                json!({"forecasts":[{"card":"a","file":{"reference":"a","hash":"y"},"at":2,"seq":8,"forecast":{"forecast":MARKER}}]})
            }
            "/v1/epochs/demo/cards/a" => {
                let mut view = adjudicate::yield_view("a");
                view["line"]["state"] = json!("cancelled");
                view["detail"]["standing"] = json!({"kind":"cancelled"});
                view
            }
            path => panic!("unexpected {path}"),
        };
        (200, body.to_string())
    });
    let out = rig
        .cmd(&api)
        .args(["--json", "forecast", "list"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let plain = rig.cmd(&api).args(["forecast", "list"]).output().unwrap();
    let (listed, error) = text(&plain);
    assert!(
        listed.contains(MARKER) && listed.contains("cancelled"),
        "{error}: {listed}"
    );
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        rows[0],
        json!({"card":"live","file":{"reference":"live","hash":"x"},"at":1,"seq":1})
    );
    assert_eq!(rows[1]["forecast"]["forecast"], MARKER);
    assert_eq!(rows[1]["end"]["kind"], "cancelled");
}

#[test]
fn check_reports_unknown_lanes_missing_prompt_and_missing_price_together() {
    let rig = configured(ANSWER, 1);
    rig.settings(
        &fs::read_to_string(rig.path("settings.toml"))
            .unwrap()
            .replace("['build']", "['unknown','other']")
            .replace("prompt='prompt'", "prompt='missing'")
            .replace("model='model-b'", "model='unpriced'"),
    );
    let api = rig.basic(vec![]).serve();
    let out = rig
        .run_with_args(rig.cmd(&api), "60", &["--check"])
        .output();
    let log = text(&out).1;
    for problem in [
        "unknown lane unknown",
        "unknown lane other",
        "missing",
        "unpriced",
    ] {
        assert!(log.contains(problem), "{log}");
    }
}

#[test]
fn the_daily_limit_expires_after_24_hours_across_restarts() {
    let rig = configured(ANSWER, 1);
    let api = serve(&rig, false, false);
    create(&rig.path("preceptor/logs"));
    let record = rig.path("preceptor/logs/earlier.yield.json");
    let started = |age| {
        fs::write(
            &record,
            json!({"epoch":"demo","card":"earlier","at":rig.now-age}).to_string(),
        )
        .unwrap()
    };
    started(23u64 * 3600);
    passes(&rig, &api);
    assert!(api.admissions().is_empty());
    started(24u64 * 3600);
    let runner = rig.run(&api, "1");
    calls(&api, "/forecast", 1);
    runner.stop();
    assert_eq!(api.admissions().len(), 1);
}
