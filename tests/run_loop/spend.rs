use super::*;
use std::io::Write;

fn limit(rig: &Rig, value: &str) {
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        "[run]\nspend_limit_usd = {value}\n{settings}\n[lanes.ship]\ncheckout = 'work'\nlogs = 'logs/ship'\n"
    ));
}

fn record(path: &Path, amount: Option<f64>) {
    create(path.parent().unwrap());
    let mut file = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)
        .unwrap();
    let row = json!({"epoch":"other","card":"item","lane":"review","launch":"one",
                     "ended_at":42,"cost_usd":amount});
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
        .output()
        .unwrap()
}

fn total(rig: &Rig) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("XDG_STATE_HOME", rig.path("state"))
        .env("HOME", rig.path("home"))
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
    // Same timestamp and launch as before the reset, but a new finish.
    record(&path, Some(0.25));
    assert_eq!(total(&rig), json!({"cost_usd":0.25,"unknown":0,"runs":1}));
    assert_eq!(fs::read_to_string(path).unwrap().lines().count(), 5);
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
fn spend_crossing_allows_the_in_flight_retry_and_worker_only() {
    let rig = Rig::new();
    limit(&rig, "1.5");
    let path = rig.path("state/cm/spend.jsonl");
    record(&path, Some(1.49));
    record(&path, None);
    let mut state = rig.basic(vec![
        lane("build", &["one", "two"], 2, 0),
        lane("ship", &["three"], 1, 0),
    ]);
    state.events[0]["at"] = json!(rig.now - 2 * 86400);
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") && first.replace(false) {
            record(&path, Some(0.02));
            return (503, problem("store", "try again"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let claims = calls(&api, "/claims", 1);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 2, "{log}");
    assert_eq!(starts[0].json(), starts[1].json());
    assert_eq!(claims[0].json()["launch"], starts[0].json()["launch"]);
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
    logging::has(&log, &["cm run: owner note:", "$1.51", "$1.50"]);
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 2);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 2, "{log}");
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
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
