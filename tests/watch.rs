//! The blocking watch against a changing API and local runner snapshots.

#![allow(clippy::disallowed_methods)]

mod common;

use common::{
    Request, StandIn, board_read, cm_command, empty_board, no_history, problem, text, token,
};
use serde_json::{Value, json};
use std::cell::Cell;
use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn rig() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    token(&dir.path().join("tokens"), "demo", "read", None);
    dir
}

fn watch(dir: &Path, api: &StandIn, args: &[&str]) -> Output {
    let mut child = cm_command()
        .current_dir(dir)
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", "tokens")
        .env("CM_EPOCH", "ignored")
        .env("CM_WATCH_POLL_MS", "25")
        .arg("watch")
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > Duration::from_secs(10) {
            child.kill().unwrap();
            panic!(
                "watch did not end: {:?}",
                text(&child.wait_with_output().unwrap())
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

fn wake(dir: &Path, api: &StandIn, args: &[&str]) -> String {
    let out = watch(dir, api, args);
    let (line, err) = text(&out);
    assert!(out.status.success(), "{err}");
    assert_eq!(line.lines().count(), 1, "{line}");
    assert!(api.writes().is_empty());
    line
}

fn board(cards: Vec<Value>) -> (u16, String) {
    let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
    board["cards"] = json!(cards);
    (200, board.to_string())
}

fn line(card: &str) -> Value {
    json!({"card":card,"state":"planned","lane":"disputes","stale":[],"waits_on":[]})
}

fn shown(line: Value, actor: &str) -> (u16, String) {
    let bug = line["card"].as_str().unwrap().contains("~bug~");
    let role = if bug {
        json!({"kind":"bug","why":"hand","reason":"please decide","filed":{"kind":"hand","body":"ab12"}})
    } else {
        json!({"kind":"work","commits":[],"moves":0,"pin":1,"relies_on":[],
            "file":{"hash":"00","reference":"file"}})
    };
    (200, json!({"line":line,"lineage":"one","history":[{"seq":1,"at":1,"actor":actor,"verb":"create"}],
        "detail":{"generation":1,"submissions":0,"edits":0,"notes":[],
            "counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
            "seat":{"band":if bug {"bug"} else {"work"},"position":1},
            "role":role,"standing":{"kind":"planned"}}}).to_string())
}

fn quiet(req: &Request) -> (u16, String) {
    if req.path.ends_with("/yields") {
        return (200, json!({"yields":[]}).to_string());
    }
    no_history(req).unwrap_or_else(|| panic!("unexpected {}", req.path))
}

fn card_reads(api: &StandIn) -> Vec<Vec<String>> {
    let mut polls = Vec::<Vec<String>>::new();
    for req in api.requests() {
        if board_read(&req) {
            polls.push(Vec::new());
        } else if let Some((_, card)) = req.path.split_once("/cards/") {
            polls.last_mut().unwrap().push(card.to_owned());
        }
    }
    polls
}

fn owner(dir: &Path, api: &StandIn, args: &[&str], card: &str) {
    let out = wake(dir, api, &[args, &["--json"]].concat());
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({"epoch":"demo","kind":"owner","card":card})
    );
}

#[test]
fn owner_filings_survive_claims_and_restarts_but_only_observed_claims_rearm() {
    let dir = rig();
    let names: Vec<_> = (1..=12).map(|i| format!("waiting-{i}")).collect();
    let reported: Vec<_> = names
        .iter()
        .map(|card| json!({"kind":"owner","card":card}))
        .collect();
    // State from before the watch saved filing decisions.
    let state = json!({"epochs":{"demo":{"reported":reported,"loops":{},"noted":[],"live":[]}},
        "heartbeat":null,"api":"Up"});
    fs::write(dir.path().join("tokens.watch.json"), state.to_string()).unwrap();

    let waiting: Vec<_> = names.iter().map(|name| line(name)).collect();
    let polls = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if board_read(req) {
            polls.set(polls.get() + 1);
            let mut cards = waiting.clone();
            // A claim and release between polls leaves the first three boards identical.
            if polls.get() == 4 {
                cards[0]["state"] = json!("working");
            }
            if polls.get() >= 8 {
                cards.push(line("new"));
            }
            return board(cards);
        }
        if let Some((_, card)) = req.path.split_once("/cards/") {
            return shown(line(card), "another");
        }
        quiet(req)
    });
    owner(dir.path(), &api, &[], "waiting-1");
    let reads = card_reads(&api);
    assert_eq!(reads.len(), 5);
    assert_eq!(reads[0], names);
    assert!(reads[1..].iter().all(Vec::is_empty), "{reads:?}");

    owner(dir.path(), &api, &[], "new");
    assert_eq!(&card_reads(&api)[5..], &[vec![], vec![], vec!["new"]]);
}

#[test]
fn yields_and_lane_changes_rearm_the_owner_but_only_leaving_forgets_the_filing() {
    let dir = rig();
    let polls = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if board_read(req) {
            polls.set(polls.get() + 1);
            let mut card = line("ask");
            match polls.get() {
                4 => card["lane"] = json!("build"),
                6 => return board(vec![]),
                _ => {}
            }
            return board(vec![card]);
        }
        if req.path.ends_with("/yields") && polls.get() == 2 {
            return (
                200,
                json!({"yields":[{"card":"ask","lane":"disputes",
                "kind":"round_cap","age":1,"opened":1}]})
                .to_string(),
            );
        }
        if req.path.ends_with("/cards/ask") {
            let mut card = line("ask");
            if polls.get() == 7 {
                // Claimed between the board and the first lookup after returning.
                card["state"] = json!("working");
            }
            return shown(card, "another");
        }
        quiet(req)
    });
    for poll in [1, 3, 5, 8] {
        owner(dir.path(), &api, &[], "ask");
        assert_eq!(card_reads(&api).len(), poll);
    }
    let reads = card_reads(&api);
    assert_eq!(reads[0], ["ask"]);
    assert!(reads[1..6].iter().all(Vec::is_empty), "{reads:?}");
    assert_eq!(reads[6], ["ask"]);
    assert!(reads[7].is_empty());
}

#[test]
fn a_failed_lookup_retries_without_losing_prior_filings_or_notices() {
    let dir = rig();
    let polls = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if board_read(req) {
            polls.set(polls.get() + 1);
            let mut cards = vec![line("old")];
            if polls.get() == 2 {
                cards[0]["state"] = json!("working");
            }
            if polls.get() >= 2 {
                cards.extend([line("routine"), line("retry")]);
            }
            if polls.get() >= 5 {
                cards.push(line("next"));
            }
            return board(cards);
        }
        if let Some((_, card)) = req.path.split_once("/cards/") {
            return match card {
                "retry" if polls.get() == 2 => (503, problem("store", "try again")),
                "routine" => shown(line(card), "plan"),
                _ => shown(line(card), "another"),
            };
        }
        quiet(req)
    });
    owner(dir.path(), &api, &[], "old");
    owner(dir.path(), &api, &[], "retry");
    owner(dir.path(), &api, &["--log", "actions"], "next");
    assert_eq!(
        card_reads(&api),
        [
            vec!["old"],
            vec!["routine", "retry"],
            vec!["retry"],
            vec![],
            vec!["next"]
        ]
    );
    let log = fs::read_to_string(dir.path().join("actions")).unwrap();
    assert_eq!(log.matches("routine filed by plan").count(), 1, "{log}");
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn status(at: u64) -> Value {
    json!({"epoch":"demo","since":at,"demand_at":at,"running":[],
        "held_since_reset":null,"unread":[]})
}

fn save(dir: &Path, name: &str, value: &Value) {
    fs::write(dir.join(format!("{name}.status.json")), value.to_string()).unwrap();
}

#[test]
fn a_round_cap_waits_for_grace_and_for_its_own_adjudicator() {
    let dir = rig();
    let root = dir.path().to_owned();
    let card = "a~bug~1";
    save(&root, "first", &status(now()));
    save(&root, "second", &status(now()));
    let polls = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if board_read(req) {
            return board(vec![line(card)]);
        }
        if req.path.ends_with("/yields") {
            let n = polls.get() + 1;
            polls.set(n);
            let mut next = status(now());
            next["running"] = json!([{"card":card,"opened":if n == 2 {41} else {40}}]);
            save(&root, "second", &next);
            let age = match n {
                1 => 1799,
                2 => 1800,
                _ => 1801,
            };
            return (
                200,
                json!({"yields":[{"card":card,"lane":"disputes","kind":"round_cap",
                "subject":"a","opened":41,"age":age}]})
                .to_string(),
            );
        }
        shown(line(card), "runner")
    });
    let out = wake(
        dir.path(),
        &api,
        &["--loop", "first", "--loop", "second", "--json"],
    );
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({"epoch":"demo","kind":"yield","card":card,"opened":41})
    );
    assert_eq!(api.requests().len(), 8);
}

#[test]
fn routine_owner_work_ships_and_heartbeats_only_log_then_escalation_wakes_once() {
    let dir = rig();
    let root = dir.path().to_owned();
    let polls = Cell::new(0);
    let escalation = "a~bug~1~bug~1";
    let api =
        StandIn::start(move |req, _| {
            let mut bug = line(escalation);
            bug["subject"] = json!("a~bug~1");
            if board_read(req) {
                polls.set(polls.get() + 1);
                let mut cards = vec![line("triage"), line("plan")];
                if polls.get() == 1 {
                    let mut active = line("done");
                    active["state"] = json!("working");
                    cards.push(active);
                }
                if polls.get() >= 3 {
                    cards.push(bug);
                }
                if polls.get() >= 5 {
                    cards.push(line("new"));
                }
                return board(cards);
            }
            if common::events_read(req) && polls.get() == 2 {
                return (200, json!({"lineage":"l-1", "page":"after", "entries":[
                {"seq":1, "at":1, "actor":"t", "verb":"create", "opened":["quick","cancelled"]}
            ]}).to_string());
            }
            if let Some((_, card)) = req.path.split_once("/cards/") {
                if card == escalation {
                    return shown(bug, "plan");
                }
                let mut row = line(card);
                if matches!(card, "done" | "quick") {
                    row["state"] = json!("shipped");
                } else if card == "cancelled" {
                    row["state"] = json!("cancelled");
                }
                return shown(row, card);
            }
            quiet(req)
        });
    let args = ["--log", "actions", "--heartbeat", "0"];
    let first = wake(&root, &api, &args);
    assert!(
        first.contains("kind=owner") && first.contains(escalation),
        "{first}"
    );
    assert_eq!(api.requests().iter().filter(|r| board_read(r)).count(), 3);
    let next = wake(&root, &api, &args);
    assert!(next.contains("card=new"), "{next}");
    let log = fs::read_to_string(root.join("actions")).unwrap();
    for message in [
        "work on disputes: triage filed by triage",
        "work on disputes: plan filed by plan",
        "shipped done",
        "shipped quick",
    ] {
        assert_eq!(log.matches(message).count(), 1, "{log}");
    }
    assert!(!log.contains("cancelled"), "{log}");
    assert!(log.contains("heartbeat"), "{log}");
}

#[test]
fn local_holds_and_staleness_are_independent_and_rearm_after_recovery() {
    let dir = rig();
    let root = dir.path().to_owned();
    let mut silent = status(now() - 901);
    save(&root, "quiet", &silent);
    save(&root, "busy", &status(now()));
    let busy = root.clone();
    let api = StandIn::start(move |req, _| {
        save(&busy, "busy", &status(now()));
        quiet(req)
    });
    let args = ["--loop", "busy", "--loop", "quiet"];
    let stale = wake(&root, &api, &args);
    assert!(
        stale.contains("kind=stale") && stale.contains("quiet"),
        "{stale}"
    );
    silent["held_since_reset"] = json!(0);
    silent["unread"] = json!(["claude:demo", "codex"]);
    save(&root, "quiet", &silent);
    assert!(wake(&root, &api, &args).contains("kind=spend_limit"));
    let gauge = wake(&root, &api, &args);
    assert!(
        gauge.contains("kind=gauge_unread") && gauge.contains("account=claude:demo"),
        "{gauge}"
    );
    assert!(wake(&root, &api, &args).contains("account=codex"));
    // One successful poll with no hold before the same account fails again.
    save(&root, "quiet", &status(now()));
    let path = root.clone();
    let api = StandIn::start(move |req, _| {
        let mut held = status(now());
        held["unread"] = json!(["codex"]);
        save(&path, "quiet", &held);
        quiet(req)
    });
    assert!(wake(&root, &api, &args).contains("account=codex"));
    assert_eq!(api.requests().len(), 4);
}

#[test]
fn five_consecutive_failures_report_the_last_error_and_recovery_rearms() {
    let dir = rig();
    let api = StandIn::start(|req, n| {
        if (4..6).contains(&n) || (16..18).contains(&n) {
            quiet(req)
        } else {
            (503, problem("store", &format!("failure {n}\ntry later")))
        }
    });
    for n in [10, 22] {
        let out = wake(dir.path(), &api, &[]);
        assert!(
            out.contains("kind=api_down") && out.contains(&format!("failure {n} try later")),
            "{out}"
        );
        assert_eq!(api.requests().len(), n + 1);
    }
}

#[test]
fn recovery_of_any_epoch_in_the_streak_rearms_the_outage() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a", "d"] {
        token(&dir.path().join("tokens"), name, "read", None);
    }
    let api = StandIn::start(|req, n| {
        if req.path.starts_with("/v1/epochs/d/") {
            (401, problem("token_expired", &format!("expired at {n}")))
        } else if n < 2 || (7..9).contains(&n) {
            quiet(req)
        } else {
            (503, problem("store", &format!("unavailable at {n}")))
        }
    });
    // Each watch reads a's board and yields, then fails on d, a, d, a, d.
    for fifth in [6, 13] {
        let out = wake(dir.path(), &api, &[]);
        assert!(
            out.contains("kind=api_down") && out.contains(&format!("expired at {fifth}")),
            "{out}"
        );
        assert_eq!(api.requests().len(), fifth + 1);
    }
}

#[test]
fn a_successful_board_breaks_the_failure_streak_even_if_events_fail() {
    let dir = rig();
    let api = StandIn::start(|req, n| {
        if (4..6).contains(&n) {
            quiet(req)
        } else {
            (503, problem("store", &format!("failure {n}")))
        }
    });
    // Four failures, board and yields succeed, then events and four boards fail.
    let out = wake(dir.path(), &api, &["--log", "actions"]);
    assert!(
        out.contains("kind=api_down") && out.contains("failure 10"),
        "{out}"
    );
    assert_eq!(api.requests().len(), 11);
}

#[test]
fn a_reported_outage_does_not_hide_a_later_epoch_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a", "b", "c", "d", "e", "f", "g"] {
        token(&dir.path().join("tokens"), name, "read", None);
    }
    let api = StandIn::start(|req, _| match req.path.split('/').nth(3).unwrap() {
        "g" if req.path.ends_with("/yields") => (
            200,
            json!({"yields":[{"card":"waiting","lane":"disputes","kind":"round_cap",
                    "opened":1,"age":1801}]})
            .to_string(),
        ),
        "a" | "g" => quiet(req),
        name => (
            401,
            problem("token_expired", &format!("expired for {name}")),
        ),
    });
    let down = wake(dir.path(), &api, &[]);
    assert!(
        down.contains("kind=api_down") && down.contains("expired for f"),
        "{down}"
    );
    let next = wake(dir.path(), &api, &[]);
    assert!(
        next.contains("kind=yield") && next.contains("card=waiting"),
        "{next}"
    );
}

#[test]
fn discovery_and_repeated_epoch_selection_read_only_the_right_epochs() {
    let dir = rig();
    for name in ["two", "three"] {
        token(&dir.path().join("tokens"), name, "read", None);
    }
    token(&dir.path().join("tokens"), "other", "run", None);
    for (args, expected) in [
        (vec![], vec!["demo", "three", "two"]),
        (
            vec!["--epoch", "demo", "--epoch", "two", "--yield-grace", "0"],
            vec!["demo", "two"],
        ),
    ] {
        let api = StandIn::start(|req, _| {
            if req.path == "/v1/epochs/two/yields" {
                return (
                    200,
                    json!({"yields":[{"card":"b","lane":"disputes","kind":"round_cap",
                    "opened":2,"age":1}]})
                    .to_string(),
                );
            }
            if req.path == "/v1/epochs/two/board" {
                return board(vec![line("decide")]);
            }
            if req.path.ends_with("/cards/decide") {
                return shown(line("decide"), "another");
            }
            quiet(req)
        });
        let out = wake(dir.path(), &api, &args);
        assert!(out.contains("epoch=two"), "{out}");
        assert!(
            out.contains(if args.is_empty() {
                "kind=owner"
            } else {
                "kind=yield"
            }),
            "{out}"
        );
        let requests = api.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|r| board_read(r))
                .map(|r| r.path.split('/').nth(3).unwrap())
                .collect::<Vec<_>>(),
            expected
        );
    }
}

#[test]
fn an_unreadable_snapshot_or_state_stops_without_overwriting_it() {
    let dir = rig();
    let api = StandIn::start(|req, _| quiet(req));
    for (file, args) in [
        ("missing.status.json", vec!["--loop", "missing"]),
        ("tokens.watch.json", vec![]),
    ] {
        fs::write(dir.path().join(file), "{").unwrap();
        let out = watch(dir.path(), &api, &args);
        assert!(
            !out.status.success() && text(&out).1.contains(file),
            "{out:?}"
        );
        assert_eq!(fs::read_to_string(dir.path().join(file)).unwrap(), "{");
    }
}

#[test]
fn a_refused_address_ends_the_watch_at_once_and_is_no_outage() {
    let dir = rig();
    let mut api = StandIn::start(|_, _| (500, ""));
    api.url = "http://cm.example.test".to_owned();
    for _ in 0..2 {
        let out = watch(dir.path(), &api, &[]);
        let (line, err) = text(&out);
        assert!(!out.status.success() && line.is_empty(), "{line}{err}");
        assert!(err.contains(r#"has the scheme "http":"#), "{err}");
    }
    assert!(!dir.path().join("tokens.watch.json").exists());
}

#[test]
fn a_later_failed_read_does_not_hide_a_yield_or_repeat_it_after_restart() {
    let dir = rig();
    let polls = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if board_read(req) {
            polls.set(polls.get() + 1);
        }
        if common::events_read(req) && polls.get() <= 2 {
            return (503, problem("store", "missing history"));
        }
        if req.path.ends_with("/yields") {
            let opened = if polls.get() < 4 { 1 } else { 2 };
            return (
                200,
                json!({"yields":[{"card":"ask","kind":"round_cap",
                "lane":"disputes","age":2000,"opened":opened}]})
                .to_string(),
            );
        }
        quiet(req)
    });
    for opened in [1, 2] {
        let line = wake(dir.path(), &api, &["--log", "actions"]);
        assert!(line.contains(&format!("opened={opened}")), "{line}");
    }
    assert_eq!(api.requests().iter().filter(|r| board_read(r)).count(), 4);
}

#[test]
fn a_loop_that_never_read_demand_is_timed_from_its_first_pass() {
    let dir = rig();
    let mut never = status(now() - 60);
    never["demand_at"] = Value::Null;
    save(dir.path(), "waiting", &never);
    let api = StandIn::start(|req, _| quiet(req));
    let out = wake(dir.path(), &api, &["--loop", "waiting", "--stale", "30"]);
    assert!(
        out.contains("kind=stale") && out.contains("waiting"),
        "{out}"
    );
}

/// Behind a motorcade a loop reads no demand. Its own word stands in, and goes stale too.
#[test]
fn a_loop_waiting_for_a_motorcade_is_alive_while_it_says_so() {
    let dir = rig();
    let mut held = status(now() - 901);
    held["waiting_at"] = json!(now() - 60);
    save(dir.path(), "held", &held);
    save(dir.path(), "quiet", &status(now() - 901));
    let api = StandIn::start(|req, _| quiet(req));
    let args = ["--loop", "held", "--loop", "quiet"];
    let out = wake(dir.path(), &api, &args);
    assert!(out.contains("kind=stale") && out.contains("quiet"), "{out}");
    held["waiting_at"] = json!(now() - 901);
    save(dir.path(), "held", &held);
    let out = wake(dir.path(), &api, &args);
    assert!(out.contains("kind=stale") && out.contains("held"), "{out}");
}

#[test]
fn each_failed_or_stalled_release_or_deploy_ends_one_watch_and_is_told_again_only_when_new() {
    let dir = rig();
    let root = dir.path().to_owned();
    let entry = |part: &str, state: &str, version: &str, what: &str, since: u64| {
        json!({"release":"example","part":part,"state":state,"version":version,"what":what,
            "since":since})
    };
    let entries = [
        entry(
            "release",
            "failed",
            "0.4.1",
            "the preview run 801 ended failure",
            10,
        ),
        entry(
            "deploy",
            "failed",
            "0.4.0",
            "step 3 (the pods): old digest",
            20,
        ),
        entry(
            "release",
            "stalled",
            "0.4.2",
            "waiting for the preview run 802",
            30,
        ),
        entry("release", "stalled", "unknown", "gh: HTTP 502", 40),
    ];
    let save_with = |root: &Path, releases: &[Value]| {
        let mut now = status(now());
        now["releases"] = json!(releases);
        save(root, "loop", &now);
    };
    save_with(&root, &entries);
    let api = StandIn::start(|req, _| quiet(req));
    let args = ["--loop", "loop"];
    for told in &entries {
        let line = wake(&root, &api, &args);
        assert!(line.contains("kind=release"), "{line}");
        for key in ["release", "part", "state", "version", "what"] {
            let word = told[key].as_str().unwrap();
            assert!(line.contains(key) && line.contains(word), "{word}: {line}");
        }
    }
    // None is told twice: one that failed again later is what ends the next watch.
    let path = root.clone();
    let polls = Cell::new(0);
    let again = entry(
        "release",
        "failed",
        "0.4.1",
        "the preview run 803 ended failure",
        50,
    );
    let api = StandIn::start(move |req, _| {
        polls.set(polls.get() + 1);
        if polls.get() == 6 {
            let mut now = entries.to_vec();
            now[0] = again.clone();
            save_with(&path, &now);
        }
        quiet(req)
    });
    let line = wake(&root, &api, &args);
    assert!(line.contains("run 803"), "{line}");
    assert!(api.requests().len() >= 6);
}

#[test]
fn signed_out_wakes_once_per_login_and_rearms_after_recovery() {
    let dir = rig();
    let mut held = status(now());
    held["signed_out"] = json!(["claude:one", "codex"]);
    held["unread"] = json!(["other"]);
    save(dir.path(), "first", &held);
    let api = StandIn::start(|req, _| quiet(req));
    let args = ["--loop", "first"];
    for (account, command) in [
        (
            "claude:one",
            "CLAUDE_CONFIG_DIR=~/.claude-one claude auth login",
        ),
        ("codex", "codex login --device-auth"),
    ] {
        let line = wake(dir.path(), &api, &args);
        assert!(line.contains(command), "{line}");
        assert!(
            line.contains("kind=signed_out") && line.contains(&format!("account={account}")),
            "{line}"
        );
    }
    assert!(wake(dir.path(), &api, &args).contains("kind=gauge_unread"));
    save(dir.path(), "first", &status(now()));
    let root = dir.path().to_owned();
    let api = StandIn::start(move |req, _| {
        save(&root, "first", &held);
        quiet(req)
    });
    let line = wake(dir.path(), &api, &args);
    assert!(
        line.contains("kind=signed_out") && line.contains("account=claude:one"),
        "{line}"
    );
}

#[test]
fn a_setup_hold_wakes_once_with_the_lane_and_harness_error() {
    let dir = rig();
    let mut held = status(now());
    let reason = "codex-exec: no command ran: host unavailable";
    held["setup_holds"] = json!({"check":reason});
    let warning = "Not renewing slot run. Remint with cm token mint before expiry";
    held["remint"] = json!([warning]);
    save(dir.path(), "loop", &held);
    let api = StandIn::start(|req, _| quiet(req));
    let args = ["--loop", "loop", "--json"];
    let line = || serde_json::from_str::<Value>(&wake(dir.path(), &api, &args)).unwrap();
    let remint = line();
    assert_eq!(remint["kind"], "remint");
    assert_eq!(remint["reason"], warning);
    let first = line();
    assert_eq!(first["kind"], "setup_hold");
    assert_eq!(first["lane"], "check");
    assert_eq!(first["reason"], reason);
    held["unread"] = json!(["codex"]);
    save(dir.path(), "loop", &held);
    assert_eq!(line()["kind"], "gauge_unread");
}
