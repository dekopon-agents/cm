use super::*;
use std::io::Write;

pub(super) fn limit(rig: &Rig, value: &str) {
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    script_lane(rig, "ship");
    rig.settings(&format!("[run]\nspend_limit_usd = {value}\n{settings}"));
}

pub(super) fn record(path: &Path, amount: Option<f64>) {
    record_at(path, 42, amount);
}

fn record_at(path: &Path, ended: u64, amount: Option<f64>) {
    create(path.parent().unwrap());
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    let row = json!({"epoch":"other","card":"item","lane":"review","launch":"one",
                     "ended_at":ended,"cost_usd":amount});
    writeln!(file, "{row}").unwrap();
}

fn terminal_reset(rig: &Rig, answer: &str) -> Output {
    Command::new("python3")
        .args([
            "-I",
            "-c",
            r#"
import os, pty, subprocess, sys
master, slave = pty.openpty()
os.write(master, sys.argv[2].encode())
sys.exit(subprocess.run([sys.argv[1], 'spend', 'reset'], stdin=slave, timeout=10).returncode)
"#,
            env!("CARGO_BIN_EXE_cm"),
            answer,
        ])
        .env("XDG_STATE_HOME", rig.path("state"))
        .env("HOME", rig.path("home"))
        .env_remove("CM_TOKEN_DIR")
        .output()
        .unwrap()
}

fn total(rig: &Rig) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("XDG_STATE_HOME", rig.path("state"))
        .env("HOME", rig.path("home"))
        .env_remove("CM_TOKEN_DIR")
        .args(["spend", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    serde_json::from_slice::<Value>(&out.stdout).unwrap()["total"].clone()
}

#[test]
fn spend_holds_all_starts_and_stalls_once_until_terminal_reset() {
    let rig = Rig::new();
    limit(&rig, "5000");
    let path = rig.path("state/cm/spend.jsonl");
    record(&path, Some(4999.75));
    record(&path, None);
    record(&path, Some(0.25));
    let mut state = rig.basic(vec![
        lane("build", &["one"], 1, 0),
        lane("ship", &["two"], 1, 0),
    ]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let boards = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == BOARD {
            boards.set(boards.get() + 1);
            if boards.get() == 2 {
                return (503, problem("store", "board unavailable"));
            }
        }
        if req.path.ends_with("/starts") {
            return (409, problem("nothing_claimable", "taken"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    record(&path, Some(5.));
    calls(&api, "/health", 3);
    assert_eq!(rig.status()["held_since_reset"], 0);
    assert!(requests(&api, "/starts").is_empty());
    assert!(requests(&api, "/stalls").is_empty());
    assert!(!rig.path("home/gauge-calls").exists());
    assert_eq!(total(&rig), json!({"cost_usd":5005.0,"unknown":1,"runs":4}));

    let reset = terminal_reset(&rig, "reset\n");
    assert!(reset.status.success(), "{:?}", text(&reset));
    assert!(text(&reset).1.contains("Type reset"));
    calls(&api, "/build/starts", 1);
    calls(&api, "/ship/starts", 1);
    calls(&api, "/stalls", 2);
    until(|| rig.status()["held_since_reset"].is_null().then_some(()));
    let log = text(&runner.stop()).1;
    assert!(log.contains("board unavailable"), "{log}");
    assert_eq!(log.matches("cm run: owner note:").count(), 1, "{log}");
    let note = logging::has(&log, &["$5000.00", "cm spend to inspect", "cm spend reset"]);
    assert!(note.starts_with("cm run: owner note:"), "{note}");
    assert_eq!(total(&rig), json!({"cost_usd":0.0,"unknown":0,"runs":0}));
    // A late import from before reset stays excluded. A new finish counts.
    record(&path, Some(10.));
    let reset: Value =
        serde_json::from_slice(&fs::read(path.with_extension("reset")).unwrap()).unwrap();
    let since = reset["since"].as_u64().unwrap();
    assert!(since >= rig.now);
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    writeln!(file,"{}",json!({"epoch":"other","card":"item","lane":"review","launch":"one","ended_at":since+1,"cost_usd":0.25})).unwrap();
    assert_eq!(total(&rig), json!({"cost_usd":0.25,"unknown":0,"runs":1}));
    assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 6);
}

#[test]
fn zero_spend_limit_holds_even_before_the_first_record() {
    let rig = Rig::new();
    limit(&rig, "0");
    let api = rig.basic(vec![lane("build", &["one"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    logging::has(&log, &["cm run: owner note:", "$0.00"]);
}

#[test]
fn spend_reset_refuses_pipes_wrong_answers_and_eof() {
    let rig = Rig::new();
    record(&rig.path("state/cm/spend.jsonl"), Some(2.));
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"reset\n").unwrap();
    drop(writer);
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("XDG_STATE_HOME", rig.path("state"))
        .env("HOME", rig.path("home"))
        .env_remove("CM_TOKEN_DIR")
        .args(["spend", "reset"])
        .stdin(reader)
        .output()
        .unwrap();
    assert!(
        !out.status.success() && text(&out).1.contains("terminal"),
        "{:?}",
        text(&out)
    );
    for answer in ["yes\n", "\x04"] {
        let out = terminal_reset(&rig, answer);
        assert!(
            !out.status.success() && text(&out).1.contains("cancelled"),
            "{:?}",
            text(&out)
        );
    }
    assert_eq!(total(&rig)["cost_usd"], 2.);
}

#[test]
fn six_starts_read_spend_once_per_folder_in_one_pass() {
    let rig = Rig::new();
    limit(&rig, "100");
    let table = fs::read_to_string(rig.path(LANES)).unwrap();
    fs::write(
        rig.path(LANES),
        table.replace("capacity = 1,", "capacity = 3,"),
    )
    .unwrap();
    token(&rig.path("tokens"), "demo", "work", Some("ship"));
    for epoch in ["first", "second"] {
        token(&rig.path("tokens"), epoch, "read", None);
    }
    let state = rig.basic(vec![
        lane("build", &["one", "two", "three"], 3, 0),
        lane("ship", &["four", "five", "six"], 3, 0),
    ]);
    let api = StandIn::start(move |req, _| {
        if spend_read(req) {
            return state.runs.answer(req);
        }
        if req.path.ends_with("/claims") {
            return (409, problem("nothing_claimable", "taken"));
        }
        state.answer(req)
    });
    let build = api.hold(1, |r| r.path.ends_with("/build/starts"));
    let runner = rig.run(&api, "60");
    calls(&api, "/ship/starts", 1);
    drop(build);
    calls(&api, "/health", 1);
    let claims = calls(&api, "/claims", 6);
    let log = text(&runner.stop()).1;
    assert_eq!(api.admissions().len(), 3, "{log}");
    assert_eq!(requests(&api, "/starts").len(), 6, "{log}");
    assert_eq!(claims.len(), 6, "{log}");
    let mut launches = BTreeSet::new();
    for (lane, cards) in [
        ("build", ["one", "two", "three"]),
        ("ship", ["four", "five", "six"]),
    ] {
        let starts = requests(&api, &format!("/{lane}/starts"));
        assert_eq!(starts.len(), 3, "{log}");
        for (req, card) in starts.iter().zip(cards) {
            let start = req.json();
            let launch = start["launch"].as_str().unwrap();
            assert!(launches.insert(launch.to_owned()));
            assert!(
                claims.iter().any(|claim| {
                    let body = claim.json();
                    body["launch"] == launch && body["card"] == card
                }),
                "{card}: {log}"
            );
        }
    }
    let reads = spend_reads(&api);
    assert_eq!(reads.len(), 3);
    assert_eq!(
        reads,
        [
            "/v1/epochs/demo/runs?limit=1",
            "/v1/epochs/first/runs?limit=1",
            "/v1/epochs/second/runs?limit=1"
        ]
    );
}

#[test]
fn three_passes_keep_other_epochs_spend_until_reset() {
    let rig = Rig::new();
    limit(&rig, "5");
    for epoch in ["first", "second"] {
        token(&rig.path("tokens"), epoch, "read", None);
    }
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path == "/v1/epochs/first/runs?limit=1" {
            return (
                200,
                json!({"runs":[],"by_model":{},"by_stage":{"build":{"runs":1,"cost_usd":6.}}})
                    .to_string(),
            );
        }
        if spend_read(req) {
            return state.runs.answer(req);
        }
        state.answer(req)
    });
    let third = api.hold(3, |req| req.path == "/health");
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 3);
    assert!(requests(&api, "/starts").is_empty());
    assert_eq!(rig.status()["held_since_reset"], 0);
    assert_eq!(
        spend_reads(&api),
        [
            "/v1/epochs/demo/runs?limit=1",
            "/v1/epochs/first/runs?limit=1",
            "/v1/epochs/second/runs?limit=1",
            "/v1/epochs/demo/runs?limit=1",
            "/v1/epochs/demo/runs?limit=1",
        ]
    );
    fs::write(rig.path("state/cm/spend.reset"), r#"{"since":43}"#).unwrap();
    drop(third);
    calls(&api, "/starts", 1);
    let log = text(&runner.stop()).1;
    logging::has(&log, &["spent $6.00", "1 from API"]);
    assert_eq!(
        &spend_reads(&api)[5..],
        [
            "/v1/epochs/demo/runs?limit=1&since=43",
            "/v1/epochs/first/runs?limit=1&since=43",
            "/v1/epochs/second/runs?limit=1&since=43",
        ],
        "{log}"
    );
}

#[test]
fn a_failed_other_epoch_holds_starts_and_retries_next_pass() {
    let rig = Rig::new();
    limit(&rig, "5");
    for epoch in ["first", "second"] {
        token(&rig.path("tokens"), epoch, "read", None);
    }
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let offline = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            offline.set(false);
        }
        if req.path == "/v1/epochs/second/runs?limit=1" && offline.get() {
            return (503, problem("store", "runs offline"));
        }
        if spend_read(req) {
            return state.runs.answer(req);
        }
        state.answer(req)
    });
    let first = api.hold(1, |req| req.path == "/health");
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    assert!(requests(&api, "/starts").is_empty());
    let before = spend_reads(&api);
    assert!(before.len() > 3);
    assert!(
        before[2..]
            .iter()
            .all(|p| p == "/v1/epochs/second/runs?limit=1")
    );
    drop(first);
    calls(&api, "/starts", 1);
    let log = text(&runner.stop()).1;
    logging::has(&log, &["runs offline", "Skipping starts"]);
    assert_eq!(
        &spend_reads(&api)[before.len()..],
        [
            "/v1/epochs/demo/runs?limit=1",
            "/v1/epochs/second/runs?limit=1"
        ],
        "{log}"
    );
}

#[test]
fn a_delivery_after_the_cached_read_keeps_the_limit_held() {
    let rig = Rig::new();
    limit(&rig, "5");
    token(&rig.path("tokens"), "other", "read", None);
    let path = rig.path("state/cm/spend.jsonl");
    create(path.parent().unwrap());
    fs::write(&path, pending("other", 1, 5.)).unwrap();
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let other = RunStore::default();
    let api = StandIn::start(move |req, _| {
        if req.path.split('?').next() == Some("/v1/epochs/other/runs") {
            return other.answer(req);
        }
        if spend_read(req) {
            return state.runs.answer(req);
        }
        state.answer(req)
    });
    let first = api.hold(1, |req| req.path == "/health");
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    assert!(posts(&api).is_empty());
    token(&rig.path("tokens"), "other", "work", Some("build"));
    token(&rig.path("tokens"), "new", "read", None);
    drop(first);
    calls(&api, "/health", 3);
    let log = text(&runner.stop()).1;
    assert_eq!(posts(&api).len(), 1, "{log}");
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    assert_eq!(
        spend_reads(&api),
        [
            "/v1/epochs/demo/runs?limit=1",
            "/v1/epochs/other/runs?limit=1",
            "/v1/epochs/demo/runs?limit=1",
            "/v1/epochs/new/runs?limit=1",
            "/v1/epochs/demo/runs?limit=1",
        ],
        "{log}"
    );
}

#[test]
fn spend_crossing_during_client_setup_stops_the_whole_round() {
    let rig = Rig::new();
    let state = starts::three(&rig, 1);
    limit(&rig, "1.5");
    let api = state.serve();
    let first = api.hold(1, |r| r.path.ends_with("/quota/admit"));
    let runner = rig.run(&api, "60");
    calls(&api, "/quota/admit", 3);
    gauges::during_client_setup(&rig, first, || {
        record(&rig.path("state/cm/spend.jsonl"), Some(1.51));
    });
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    logging::has(&log, &["cm run: owner note:", "$1.51", "$1.50"]);
}

#[test]
fn spend_crossing_allows_only_the_three_sent_starts_and_their_retries() {
    let rig = Rig::new();
    let mut state = starts::three(&rig, 2);
    limit(&rig, "1.5");
    let path = rig.path("state/cm/spend.jsonl");
    record(&path, Some(1.49));
    record(&path, None);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/build/starts") && first.replace(false) {
            return (503, problem("store", "try again"));
        }
        state.answer(req)
    });
    let held = starts::hold_starts(&api);
    let runner = rig.run(&api, "60");
    starts::first_round(&api);
    record(&path, Some(0.02));
    drop(held);
    calls(&api, "/health", 1);
    calls(&api, "/asks", 3);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 4, "{log}");
    let starts = requests(&api, "/build/starts");
    assert_eq!(starts[0].json(), starts[1].json());
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 3);
    for name in ["build", "check", "review"] {
        let sent = requests(&api, &format!("/{name}/starts"))[0].json();
        assert!(
            claims
                .iter()
                .any(|claim| claim.json()["launch"] == sent["launch"])
        );
    }
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
    let notice = ["cm run: owner note:", "$1.51", "$1.50"];
    logging::has(&log, &notice);

    let health = requests(&api, "/health").len();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", health + 1);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 4, "{log}");
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
    logging::has(&log, &notice);
    assert_eq!(log.matches("cm run: owner note:").count(), 1);
}

#[test]
fn unreadable_spend_holds_only_a_configured_loop() {
    let rig = Rig::new();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    limit(&rig, "1");
    create(&rig.path("state/cm"));
    fs::write(rig.path("state/cm/spend.jsonl"), "{").unwrap();
    let mut state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let api = state.serve();
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    assert!(requests(&api, "/starts").is_empty());
    assert!(requests(&api, "/stalls").is_empty());
    assert!(rig.status()["held_since_reset"].is_null());
    rig.settings(&settings);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(log.matches("spend.jsonl: line 1").count(), 1, "{log}");
    assert_eq!(requests(&api, "/starts").len(), 1);
}

fn spend_json(rig: &Rig, api: &StandIn, args: &[&str]) -> Value {
    let out = rig
        .cmd(api)
        .args(["spend", "--json"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    serde_json::from_slice(&out.stdout).unwrap()
}

pub(super) fn posts(api: &StandIn) -> Vec<Request> {
    requests(api, "/runs")
        .into_iter()
        .filter(|r| r.method == "POST")
        .collect()
}

#[test]
fn codex_report_survives_an_outage_and_the_next_pass_sends_the_whole_run() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let started = json!({"type":"thread.started","thread_id":"session-1","extra":true});
    let completed = json!({"type":"turn.completed","usage":{"input_tokens":20,"cached_input_tokens":7,
        "output_tokens":9,"reasoning_output_tokens":3}});
    tool(
        &rig.path("bin"),
        "harness",
        &format!("echo '{started}'\necho '{completed}'\necho end\n{HARNESS}"),
    );
    let first = Cell::new(true);
    let file = rig.path("state/cm/spend.jsonl");
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/runs") && first.replace(false) {
            let line: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
            assert_eq!(line["delivery"]["id"], req.json()["id"]);
            assert_eq!(line["record"], req.json()["record"]);
            return (503, problem("store", "offline"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 1);
    calls(&api, "/runs", 2);
    calls(&api, "/health", 3);
    runner.stop();
    let sent = posts(&api);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].body, sent[1].body);
    assert_eq!(
        sent[0].header("authorization"),
        requests(&api, "/claims")[0].header("authorization")
    );
    let body = sent[0].json();
    assert_eq!(body["record"], json!([started, completed]));
    assert_eq!(body["session"], "session-1");
    assert_eq!(body["input_tokens"], 20);
    assert_eq!(body["stage"], "build");
    assert_eq!(body["client_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["generation"], 1);
    assert_eq!(body["pins"], json!([]));
    assert_eq!(
        body["packet_hash"],
        "464b478d3db18d687d94b65f62adef44daf8514787360b7e83bb2923f060bb6d"
    );
    assert_eq!(
        spend_json(&rig, &api, &[])["sources"],
        json!({"api":1,"outbox":0})
    );
    assert_eq!(posts(&api).len(), 2);
}

#[test]
fn push_imports_once_and_keeps_the_price_across_a_lost_reply() {
    let rig = Rig::new();
    create(&rig.path("state/cm"));
    let path = rig.path("state/cm/spend.jsonl");
    let old = json!({"epoch":"demo","card":"item","lane":"build","launch":"same","ended_at":42,
        "harness":"claude-print","model":"example","cost_usd":null,
        "usage":{"input_tokens":1000000,"cached_input_tokens":1000000,"cache_write_input_tokens":1000000,"output_tokens":1000000}});
    fs::write(&path, format!("{old}\n{old}\n")).unwrap();
    let price = |input| {
        rig.settings(&format!(
            "[prices.example]\ninput = {input}\ncached_input = 1\ncache_write = 3\noutput = 4\n"
        ))
    };
    price(2);
    let state = rig.basic(vec![]);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        let answer = state.answer(req);
        if req.method == "POST" && first.replace(false) {
            return (503, problem("store", "lost receipt"));
        }
        answer
    });
    let push = || spend_json(&rig, &api, &["push", "--settings", "settings.toml"]);
    assert_eq!(push(), json!({"stored":1,"unsent":1}));
    price(999);
    assert_eq!(push(), json!({"stored":1,"unsent":0}));
    assert_eq!(push(), json!({"stored":0,"unsent":0}));
    let sent = posts(&api);
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0].body, sent[2].body);
    assert_ne!(sent[0].json()["id"], sent[1].json()["id"]);
    for request in sent {
        let run = request.json();
        assert_eq!(run["input_tokens"], 3_000_000);
        assert_eq!(run["cost_usd"], 10.);
        assert_eq!(run.get("record"), Some(&Value::Null));
    }
    // The same report is available on a machine with no outbox.
    fs::rename(&path, rig.path("archive")).unwrap();
    assert_eq!(
        spend_json(&rig, &api, &[])["total"],
        json!({"cost_usd":20.,"runs":2,"unknown":0})
    );
    fs::write(path.with_extension("reset"), r#"{"since":43}"#).unwrap();
    assert_eq!(spend_json(&rig, &api, &[])["total"]["runs"], 0);
    assert!(
        api.requests()
            .last()
            .unwrap()
            .path
            .ends_with("/runs?limit=512&since=43")
    );
}

#[test]
fn spend_deduplicates_a_lost_receipt_and_the_limit_counts_both_until_retry() {
    let rig = Rig::new();
    limit(&rig, "5");
    create(&rig.path("state/cm"));
    let path = rig.path("state/cm/spend.jsonl");
    let old = json!({"epoch":"demo","card":"item","lane":"build","launch":"same","ended_at":42,"cost_usd":5.});
    fs::write(&path, format!("{old}\n")).unwrap();
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let lost = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        let answer = state.answer(req);
        if req.method == "POST" && req.path.ends_with("/runs") && lost.get() < 3 {
            lost.set(lost.get() + 1);
            return (200, json!({"id":"another"}).to_string());
        }
        answer
    });
    let local = spend_json(&rig, &api, &[]);
    assert_eq!(local["sources"], json!({"api":0,"outbox":1}));
    let held = |amount, source| {
        let health = requests(&api, "/health").len();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", health + 1);
        let log = text(&runner.stop()).1;
        logging::has(&log, &[amount, source]);
        assert!(requests(&api, "/starts").is_empty());
    };
    held("spent $5.00", "0 from API, 1 from outbox");
    assert_eq!(spend_json(&rig, &api, &["push"])["unsent"], 1);
    held("spent $10.00", "1 from API, 1 from outbox");
    let remote = spend_json(&rig, &api, &[]);
    assert_eq!(remote["sources"], json!({"api":1,"outbox":0}));
    for field in ["total", "by_card", "by_lane", "by_model", "since"] {
        assert_eq!(local[field], remote[field]);
    }
    assert_eq!(posts(&api).len(), 3);
    held("spent $5.00", "1 from API, 0 from outbox");
    assert_eq!(posts(&api).len(), 4);
}

#[test]
fn a_spend_outage_retries_only_the_failed_epoch_and_starts_once_that_pass() {
    let rig = Rig::new();
    limit(&rig, "3");
    token(&rig.path("tokens"), "other", "read", None);
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if spend_read(req) && req.path == "/v1/epochs/other/runs?limit=1" {
            if first.replace(false) {
                return (503, problem("store", "runs offline"));
            }
            return (
                200,
                json!({"runs":[],"by_model":{},"by_stage":{"build":{"runs":1,"cost_usd":2.}}})
                    .to_string(),
            );
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(
        spend_reads(&api),
        [
            "/v1/epochs/demo/runs?limit=1",
            "/v1/epochs/other/runs?limit=1",
            "/v1/epochs/other/runs?limit=1"
        ],
        "{log}"
    );
    logging::has(&log, &["runs offline", "sending again"]);
    assert!(!log.contains("Skipping starts"), "{log}");
    assert_eq!(requests(&api, DEMAND).len(), 1);
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    let claims = calls(&api, "/claims", 1);
    assert_eq!(claims[0].json()["card"], "one");
}

#[test]
fn spend_pages_all_readable_epochs_and_a_failed_first_page_holds_starts() {
    let rig = Rig::new();
    limit(&rig, "6");
    token(&rig.path("tokens"), "another", "read", None);
    if !rig.path("tokens/Another").exists() {
        token(&rig.path("tokens"), "Another", "read", None);
    }
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let fail = rig.path("fail");
    let api = StandIn::start(move |req, _| {
        if req.path.contains("/runs") {
            let raw = req.path.split('/').nth(3).unwrap().to_ascii_lowercase();
            let epoch = raw.as_str();
            let second = req.path.ends_with("?after=more&limit=512");
            if epoch == "demo" && fail.exists() {
                return (503, problem("store", "missing page"));
            }
            let id = match (epoch, second) {
                ("demo", _) => 1,
                (_, false) => 2,
                (_, true) => 3,
            };
            let run = json!({"id":format!("{id:032x}"),"epoch":epoch,"stage":"build","card":"item","client_version":"old",
                "harness":"test","model":"example","effort":"high","record":null,"cost_usd":2.,"ended":12});
            let count = if epoch == "another" { 2 } else { 1 };
            let mut page = json!({"runs":[run],"by_model":{},"by_stage":{"build":{"runs":count,"cost_usd":2. * count as f64}}});
            if epoch == "another" && !second {
                page["next"] = json!("more");
            }
            return (200, page.to_string());
        }
        state.answer(req)
    });
    let report = spend_json(&rig, &api, &[]);
    assert_eq!(report["total"]["cost_usd"], 6.);
    assert_eq!(report["sources"]["api"], 3);
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    logging::has(&log, &["spent $6.00", "3 from API"]);
    assert_eq!(requests(&api, "/runs").len(), 5);
    fs::write(rig.path("fail"), "").unwrap();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 2);
    let log = text(&runner.stop()).1;
    logging::has(
        &log,
        &[
            "epoch demo's runs can't be read",
            "missing page. Skipping starts",
        ],
    );
    assert_eq!(log.matches("Skipping starts").count(), 1, "{log}");
    assert!(requests(&api, "/starts").is_empty());
}

fn store_run(store: &RunStore, epoch: &str, id: u32) {
    let run = json!({"id":format!("{id:032x}"),"epoch":epoch,"card":"item","stage":"build",
        "harness":"test","model":"example","effort":"high","ended":42,"client_version":"old",
        "record":null,"cost_usd":4.});
    let (status, body) = store.answer(&Request {
        method: "POST".into(),
        path: String::new(),
        headers: vec![],
        body: run.to_string().into_bytes(),
    });
    assert_eq!(status, 200, "{body}");
}

#[test]
fn spend_reports_eleven_hundred_runs_in_three_pages() {
    let rig = Rig::new();
    let state = rig.basic(vec![]);
    for id in 1..=1100 {
        store_run(&state.runs, "demo", id);
    }
    let api = state.serve();
    let report = spend_json(&rig, &api, &[]);
    assert_eq!(
        report,
        json!({
            "sources":{"api":1100,"outbox":0},
            "since":42,
            "total":{"runs":1100,"cost_usd":4400.,"unknown":0},
            "by_model":[{"name":"example","runs":1100,"cost_usd":4400.,"unknown":0}],
            "by_lane":[{"name":"build","runs":1100,"cost_usd":4400.,"unknown":0}],
            "by_card":[{"name":"demo/item","runs":1100,"cost_usd":4400.,"unknown":0}]
        })
    );
    assert_eq!(
        spend_reads(&api),
        [
            "/v1/epochs/demo/runs?limit=512",
            "/v1/epochs/demo/runs?after=512&limit=512",
            "/v1/epochs/demo/runs?after=1024&limit=512",
        ]
    );
}

#[test]
fn the_limit_reads_one_page_for_a_hundred_acknowledged_runs() {
    let rig = Rig::new();
    limit(&rig, "100");
    let path = rig.path("state/cm/spend.jsonl");
    create(path.parent().unwrap());
    let mut lines = String::new();
    for n in 0..100 {
        let (stage, cost) = if n % 2 == 0 {
            ("build", 1.25)
        } else {
            ("review", 0.75)
        };
        let row = json!({"epoch":"demo","card":"item","lane":stage,"launch":"same",
                         "ended_at":42,"cost_usd":cost});
        lines.push_str(&format!("{row}\n"));
    }
    fs::write(&path, &lines).unwrap();
    // Even the first row counts. It ended in the same second as the next one.
    let offset = lines.find('\n').unwrap() + 1;
    fs::write(path.with_extension("reset"), offset.to_string()).unwrap();
    let api = rig.basic(vec![lane("build", &["one"], 1, 0)]).serve();
    let local = spend_json(&rig, &api, &[]);
    assert_eq!(local["sources"], json!({"api":0,"outbox":100}));
    assert_eq!(
        spend_json(&rig, &api, &["push"]),
        json!({"stored":100,"unsent":0})
    );
    let remote = spend_json(&rig, &api, &[]);
    assert_eq!(remote["total"], local["total"]);
    assert_eq!(remote["total"]["cost_usd"], 100.);
    assert_eq!(remote["sources"], json!({"api":100,"outbox":0}));
    assert_eq!(posts(&api).len(), 100);
    let before = spend_reads(&api);
    assert_eq!(before, ["/v1/epochs/demo/runs?limit=512&since=42"; 2]);
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    assert_eq!(rig.status()["held_since_reset"], 42);
    let log = text(&runner.stop()).1;
    logging::has(&log, &["spent $100.00", "100 from API, 0 from outbox"]);
    assert!(requests(&api, "/starts").is_empty());
    assert_eq!(
        &spend_reads(&api)[before.len()..],
        ["/v1/epochs/demo/runs?limit=1&since=42"]
    );
}

#[test]
fn old_reset_at_eof_uses_marker_time_until_the_next_line() {
    let rig = Rig::new();
    let path = rig.path("state/cm/spend.jsonl");
    record(&path, Some(10.));
    let marker = path.with_extension("reset");
    fs::write(&marker, path.metadata().unwrap().len().to_string()).unwrap();
    let time = marker
        .metadata()
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let api = rig.basic(vec![]).serve();
    assert_eq!(spend_json(&rig, &api, &[])["total"]["runs"], 0);
    assert_eq!(
        requests(&api, "/runs")[0].path,
        format!("/v1/epochs/demo/runs?limit=512&since={time}")
    );
    record(&path, Some(1.));
    assert_eq!(spend_json(&rig, &api, &[])["total"]["cost_usd"], 11.);
    assert_eq!(
        requests(&api, "/runs")[1].path,
        "/v1/epochs/demo/runs?limit=512&since=42"
    );
}

#[test]
fn oversized_record_stays_whole_and_does_not_block_later_runs() {
    let rig = Rig::new();
    let state = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.body.len() > 1024 * 1024 {
            return (413, "too large".to_owned());
        }
        state.answer(req)
    });
    let file = rig.path("state/cm/spend.jsonl");
    create(file.parent().unwrap());
    let big = "x".repeat(1024 * 1024);
    let mut lines = String::new();
    for (id, record) in [(1, &big[..]), (2, &big[..]), (3, "short")] {
        lines.push_str(&format!("{}\n",json!({"epoch":"demo","card":"item","lane":"build",
            "launch":"same","ended_at":id,"cost_usd":1.,"record":{"result":record},
            "delivery":{"id":format!("{id:032x}"),"generation":1,"client_version":"previous","packet_hash":"a"}})));
    }
    fs::write(&file, &lines).unwrap();
    let out = rig.cmd(&api).args(["spend", "--json"]).output().unwrap();
    assert!(out.status.success());
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["total"]["cost_usd"], 3.);
    assert_eq!(report["sources"], json!({"api":1,"outbox":2}));
    assert_eq!(text(&out).1.matches("kept in outbox").count(), 1);
    let sent = posts(&api);
    assert_eq!(
        sent.iter()
            .map(|req| req.json()["ended"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    assert_eq!(
        sent[0].json()["record"]["result"].as_str().unwrap().len(),
        big.len()
    );
    assert_eq!(sent[0].json()["client_version"], "previous");
    assert_eq!(fs::read_to_string(file).unwrap(), lines);
}

/// An outbox line written with its run id, as cm writes one now.
fn pending(epoch: &str, id: u8, cost: f64) -> String {
    let row = json!({"epoch":epoch,"card":"item","lane":"build","launch":"same","ended_at":42,
        "cost_usd":cost,"delivery":{"id":format!("{id:032x}"),"generation":1,
        "client_version":"previous","packet_hash":"a"}});
    format!("{row}\n")
}

#[test]
fn one_read_token_reads_every_epoch_with_a_token_folder() {
    let rig = Rig::new();
    limit(&rig, "100");
    let tokens = rig.path("tokens");
    // A finished epoch's own read token ran out. Another epoch's folder holds a work token
    // alone, and the API knows no epoch by the last folder's name.
    token_for(&tokens, "finished", "read", None, "-1h");
    token(&tokens, "workonly", "work", Some("build"));
    token(&tokens, "leftover", "read", None);
    let path = rig.path("state/cm/spend.jsonl");
    create(path.parent().unwrap());
    fs::write(&path, pending("workonly", 1, 3.)).unwrap();
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let (finished, workonly) = (RunStore::default(), RunStore::default());
    store_run(&finished, "finished", 2);
    store_run(&finished, "finished", 3);
    let api = StandIn::start(move |req, _| {
        if let Some(refused) = run_out(req) {
            return refused;
        }
        match req.path.split('/').nth(3) {
            Some("finished") => finished.answer(req),
            Some("workonly") => workonly.answer(req),
            Some("leftover") => (404, problem("no_such_epoch", "no such epoch")),
            _ => state.answer(req),
        }
    });
    // The first report sends the pending run. It stays in the total read from the API.
    for _ in 0..2 {
        let report = spend_json(&rig, &api, &[]);
        assert_eq!(
            report["total"],
            json!({"cost_usd":11.,"runs":3,"unknown":0})
        );
        assert_eq!(report["sources"], json!({"api":3,"outbox":0}));
    }
    assert_eq!(posts(&api).len(), 1);
    let runner = rig.run(&api, "60");
    calls(&api, "/starts", 1);
    calls(&api, "/asks", 1);
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert!(!log.contains("can't be read"), "{log}");
    rig.settings(
        &fs::read_to_string(rig.path("settings.toml"))
            .unwrap()
            .replace("spend_limit_usd = 100", "spend_limit_usd = 11"),
    );
    let health = requests(&api, "/health").len();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", health + 1);
    let log = text(&runner.stop()).1;
    logging::has(&log, &["spent $11.00", "from API"]);
    assert_eq!(requests(&api, "/starts").len(), 1);
}

#[test]
fn a_run_of_an_epoch_with_no_token_folder_stays_unsent_without_a_word() {
    let rig = Rig::new();
    let path = rig.path("state/cm/spend.jsonl");
    create(path.parent().unwrap());
    fs::write(&path, pending("absent", 1, 2.)).unwrap();
    let state = rig.basic(vec![]);
    let refuse = rig.path("refuse");
    let api = StandIn::start(move |req, _| {
        if req.method == "POST" && refuse.exists() {
            return (503, problem("store", "offline"));
        }
        state.answer(req)
    });
    let mut command = rig.cmd(&api);
    command.env("RUST_LOG", "debug");
    let runner = rig.run_with(command, "1");
    calls(&api, "/health", 2);
    let log = text(&runner.stop()).1;
    assert!(posts(&api).is_empty(), "{log}");
    assert!(!log.contains("outbox"), "{log}");
    assert!(!log.contains("absent"), "{log}");
    let out = rig.cmd(&api).args(["spend", "--json"]).output().unwrap();
    assert_eq!(text(&out).1, "");
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report["total"]["cost_usd"], 2.);
    assert_eq!(report["sources"], json!({"api":0,"outbox":1}));
    assert_eq!(
        spend_json(&rig, &api, &["push"]),
        json!({"stored":0,"unsent":1})
    );
    // It doesn't use up the one line a pass has for a send that fails.
    fs::write(&path, pending("absent", 1, 2.) + &pending("demo", 2, 1.)).unwrap();
    fs::write(rig.path("refuse"), "").unwrap();
    let out = rig.cmd(&api).args(["spend", "--json"]).output().unwrap();
    let said = text(&out).1;
    assert_eq!(said.matches("kept in outbox").count(), 1, "{said}");
    assert!(said.contains("offline"), "{said}");
}

#[test]
fn a_sum_that_rounds_under_the_limit_holds_wherever_its_runs_are() {
    // In floating point 0.7 and 0.2 add up to just under 0.9.
    for epochs in [["other", "other"], ["demo", "other"], ["demo", "demo"]] {
        let rig = Rig::new();
        limit(&rig, "0.9");
        let path = rig.path("state/cm/spend.jsonl");
        create(path.parent().unwrap());
        fs::write(
            &path,
            pending(epochs[0], 1, 0.7) + &pending(epochs[1], 2, 0.2),
        )
        .unwrap();
        let api = rig.basic(vec![lane("build", &["one"], 1, 0)]).serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let log = text(&runner.stop()).1;
        logging::has(&log, &["spent $0.90 (limit $0.90)"]);
        assert!(requests(&api, "/starts").is_empty(), "{epochs:?}: {log}");
        let stored = epochs.iter().filter(|epoch| **epoch == "demo").count();
        assert_eq!(posts(&api).len(), stored);
    }
}

/// Whether `req` reads runs, as the spend limit does.
fn spend_read(req: &Request) -> bool {
    req.method == "GET" && req.path.contains("/runs")
}

pub(super) fn spend_reads(api: &StandIn) -> Vec<String> {
    api.requests()
        .into_iter()
        .filter(spend_read)
        .map(|r| r.path)
        .collect()
}

#[test]
fn an_interrupt_during_the_pass_spend_read_prevents_starts_and_stalls() {
    let rig = Rig::new();
    limit(&rig, "5000");
    let mut state = rig.basic(vec![lane("build", &["one", "two"], 1, 0)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let api = state.serve();
    let release = api.hold(1, spend_read);
    let runner = rig.run(&api, "60");
    calls(&api, "/runs", 1);
    runner.interrupt();
    release.send(()).unwrap();
    let log = text(&runner.finish()).1;
    assert_eq!(requests(&api, "/runs").len(), 1, "{log}");
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
}

#[test]
fn a_finish_during_the_api_read_counts_even_with_a_receipt() {
    let rig = Rig::new();
    limit(&rig, "1");
    let path = rig.path("state/cm/spend.jsonl");
    record(&path, Some(0.25));
    let api = rig.basic(vec![lane("build", &["one"], 1, 0)]).serve();
    let release = api.hold(1, spend_read);
    let runner = rig.run(&api, "60");
    calls(&api, "/runs", 1);
    // The API has already prepared its empty answer. A worker can append
    // and finish delivery before the loop gets it.
    let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
    file.try_lock().unwrap();
    file.write_all(pending("demo", 1, 0.75).as_bytes()).unwrap();
    drop(file);
    fs::write(
        path.with_extension("delivery"),
        format!("{}\n", json!({"Sent":{"id":format!("{:032x}", 1)}})),
    )
    .unwrap();
    release.send(()).unwrap();
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    logging::has(&log, &["spent $1.00", "2 from outbox"]);
}

#[test]
fn remote_spend_holds_from_the_next_pass() {
    let rig = Rig::new();
    limit(&rig, "1");
    let state = rig.basic(vec![lane("build", &["one", "two", "three"], 2, 0)]);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if spend_read(req) && !first.replace(false) {
            return (
                200,
                json!({"runs":[],"by_model":{},"by_stage":{"build":{"runs":1,"cost_usd":2.}}})
                    .to_string(),
            );
        }
        if req.path.ends_with("/claims") {
            return (409, problem("nothing_claimable", "taken"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    let log = text(&runner.stop()).1;
    assert!(!rig.path("state/cm/spend.jsonl").exists());
    let steps: Vec<_> = api
        .requests()
        .iter()
        .filter_map(|r| {
            if spend_read(r) {
                Some("read")
            } else {
                r.path.ends_with("/starts").then_some("start")
            }
        })
        .collect();
    assert_eq!(steps, ["read", "start", "start", "read"], "{log}");
    logging::has(&log, &["spent $2.00", "1 from API"]);
}

#[test]
fn a_new_outbox_counts_from_its_first_line_with_the_pass_reset() {
    let rig = Rig::new();
    limit(&rig, "1");
    let path = rig.path("state/cm/spend.jsonl");
    create(path.parent().unwrap());
    fs::write(path.with_extension("reset"), r#"{"since":42}"#).unwrap();
    let state = rig.basic(vec![lane("build", &["one", "two", "three"], 3, 0)]);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            if first.replace(false) {
                record(&path, Some(0.5));
                record_at(&path, 41, Some(5.));
                fs::write(path.with_extension("reset"), r#"{"since":43}"#).unwrap();
            } else {
                record(&path, Some(0.5));
            }
            return (409, problem("nothing_claimable", "taken"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 2, "{log}");
    assert_eq!(rig.status()["held_since_reset"], 42);
    logging::has(&log, &["spent $1.00", "2 from outbox"]);
}

#[test]
fn a_broken_line_or_a_shorter_or_missing_outbox_holds_the_next_start() {
    for damage in ["broken", "shorter", "missing"] {
        let rig = Rig::new();
        limit(&rig, "1");
        let path = rig.path("state/cm/spend.jsonl");
        record(&path, Some(0.25));
        let state = rig.basic(vec![lane("build", &["one", "two"], 2, 0)]);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                match damage {
                    "broken" => writeln!(
                        fs::OpenOptions::new().append(true).open(&path).unwrap(),
                        "{{"
                    )
                    .unwrap(),
                    "shorter" => fs::write(&path, "").unwrap(),
                    _ => fs::remove_file(&path).unwrap(),
                }
                return (409, problem("nothing_claimable", "taken"));
            }
            state.answer(req)
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        let log = text(&runner.stop()).1;
        assert_eq!(requests(&api, "/starts").len(), 1, "{damage}: {log}");
        let cause = match damage {
            "broken" => "line 2",
            "shorter" => "shortened",
            _ => "No such file",
        };
        logging::has(&log, &["cm run: spend:", "spend.jsonl", cause]);
    }
}

/// A captured run's outbox line has no launch. Only `cm spend push` and `cm capture` send it.
#[test]
fn a_captured_run_is_left_by_the_loop_and_cm_spend_and_sent_once_by_push() {
    let rig = Rig::new();
    limit(&rig, "100");
    let path = rig.path("state/cm/spend.jsonl");
    create(path.parent().unwrap());
    let captured = json!({"epoch":"demo","card":"topic","lane":"second-opinion","launch":null,
        "ended_at":42,"cost_usd":3.,"record":{"kept":true},"delivery":{"id":format!("{:032x}", 1),
        "client_version":"previous","input_tokens":5}});
    fs::write(&path, format!("{captured}\n")).unwrap();
    let api = rig.basic(vec![]).serve();
    let sends_nothing = |why: &str| {
        let health = requests(&api, "/health").len();
        let mut command = rig.cmd(&api);
        command.env("RUST_LOG", "debug");
        let runner = rig.run_with(command, "1");
        calls(&api, "/health", health + 2);
        let log = text(&runner.stop()).1;
        assert!(
            !log.contains("kept in outbox") && !log.contains("an admin token of"),
            "{why}: {log}"
        );
        let out = rig.cmd(&api).args(["spend", "--json"]).output().unwrap();
        assert_eq!(text(&out).1, "", "{why}");
        let report: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(report["total"]["cost_usd"], 3., "{why}");
        assert_eq!(report["sources"], json!({"api":0,"outbox":1}), "{why}");
        assert!(posts(&api).is_empty(), "{why}");
    };
    fs::remove_file(rig.path("tokens/demo/@admin.jwt")).ok();
    sends_nothing("with no admin token");
    let out = (rig.cmd(&api).args(["spend", "push", "--json"]).output()).unwrap();
    let (said, why) = text(&out);
    assert_eq!(said, "{\"stored\":0,\"unsent\":1}\n");
    assert!(
        why.contains("--template run:record:all --slot admin"),
        "{why}"
    );
    assert!(posts(&api).is_empty());
    token(&rig.path("tokens"), "demo", "admin", None);
    sends_nothing("with an admin token");
    let push = || spend_json(&rig, &api, &["push"]);
    assert_eq!(push(), json!({"stored":1,"unsent":0}));
    assert_eq!(push(), json!({"stored":0,"unsent":0}));
    let sent = posts(&api);
    assert_eq!(sent.len(), 1);
    let admin = fs::read_to_string(rig.path("tokens/demo/@admin.jwt")).unwrap();
    assert_eq!(
        sent[0].header("authorization").unwrap(),
        format!("Bearer {}", admin.trim())
    );
    assert_eq!(sent[0].json()["stage"], "second-opinion");
    assert_eq!(
        spend_json(&rig, &api, &[])["sources"],
        json!({"api":1,"outbox":0})
    );
}
