//! Run each wait with only a read token, one scripted card response per tick.
#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::process::Output;
use std::time::{Duration, Instant};

use common::{StandIn, cm_command, problem, text, token, tool};
use serde_json::{Value, json};

fn change(seq: u64, verb: &str, from: &str, to: &str) -> Value {
    let stood = |state| json!({"state":state,"lane":"build","generation":1});
    json!({"seq":seq,"at":seq,"actor":"worker","verb":verb,"from":stood(from),"to":stood(to),
        "counters":[],"waits_added":[],"waits_removed":[]})
}

fn verdict(seq: u64, from: &str, to: &str, gate: &str, said: &str) -> Value {
    let mut row = change(seq, "verdict", from, to);
    let id = format!("sample~{gate}~1");
    row["card"] = json!(id);
    row["why"] =
        json!({"gates":[{"card":id,"gate":gate,"verdict":said,"findings":[]}],"results":[]});
    row
}

fn view(rows: &[Value]) -> Value {
    let last = &rows.last().unwrap()["to"];
    let standing = match last["state"].as_str().unwrap() {
        "working" => {
            json!({"kind":"working","launch":"second","generation":last["generation"],"cut":false})
        }
        "submitted" => json!({"kind":"submitted","stage":0,"submission":{"adopts":[]}}),
        "shipped" => json!({"kind":"done","submission":{"adopts":[]}}),
        state => json!({"kind":state}),
    };
    json!({
        "line":{"card":"sample","state":last["state"],"lane":last["lane"],"stale":[],"waits_on":[]},
        "lineage":"first","history":[],"transitions_from":1,"transitions":rows,
        "detail":{"generation":last["generation"],"submissions":rows.iter().filter(|r| r["verb"]=="submit").count(),
            "edits":0,"notes":[],"counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
            "seat":{"band":"work","position":1},"standing":standing,
            "role":{"kind":"work","commits":[],"moves":0,"pin":1,"relies_on":[],
                "file":{"hash":"00","reference":"file"}}}
    })
}

fn wait(reads: &[(u16, String)], json: bool) -> Output {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path().join("tokens");
    token(&tokens, "demo", "read", None);
    let cursor = dir.path().join("tokens.watch.json");
    fs::write(&cursor, "untouched").unwrap();
    tool(dir.path(), "gh", "echo called > gh.log; exit 1");

    let count = reads.len();
    let replies = reads.to_vec();
    let stdout = dir.path().join("stdout");
    let file = fs::File::create(&stdout).unwrap();
    let output = file.try_clone().unwrap();
    let api = StandIn::start(move |_, n| {
        assert_eq!(file.metadata().unwrap().len(), 0, "output before reply {n}");
        replies
            .get(n)
            .cloned()
            .unwrap_or_else(|| (500, problem("store", "extra read")))
    });
    let mut command = cm_command();
    command
        .current_dir(dir.path())
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", tokens)
        .env("CM_EPOCH", "demo")
        .env("CM_WATCH_POLL_MS", "25")
        .env("PATH", dir.path())
        .args(["card", "wait", "--card", "sample"]);
    if json {
        command.arg("--json");
    }
    let start = Instant::now();
    let mut out = command.stdout(output).output().unwrap();
    out.stdout = fs::read(stdout).unwrap();
    assert!(start.elapsed() >= Duration::from_millis(25) * (count as u32 - 1));
    let requests = api.requests();
    assert_eq!(requests.len(), count, "{:?}", text(&out));
    for req in requests {
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/epochs/demo/cards/sample");
        assert!(req.header("authorization").is_some());
    }
    assert_eq!(fs::read_to_string(cursor).unwrap(), "untouched");
    assert!(!dir.path().join("gh.log").exists());
    out
}

fn result(reads: &[Value], code: i32, outcome: &str, reason: &str) {
    let replies: Vec<_> = reads.iter().map(|v| (200, v.to_string())).collect();
    for json in [false, true] {
        let out = wait(&replies, json);
        let (line, err) = text(&out);
        assert_eq!(out.status.code(), Some(code), "{line} {err}");
        assert!(err.is_empty(), "{err}");
        assert_eq!(line.lines().count(), 1);
        if json {
            assert_eq!(
                serde_json::from_str::<Value>(&line).unwrap(),
                json!({"card":"sample","outcome":outcome,"reason":reason})
            );
        } else {
            assert_eq!(
                line,
                format!("card=sample outcome={outcome} reason={reason}\n")
            );
        }
    }
}

fn repair() -> Value {
    let mut row = verdict(8, "submitted", "planned", "review", "fix");
    // The last reader accepted. The deciding verdict belongs to the first reader.
    row["card"] = json!("sample~second~1");
    row
}

#[test]
fn only_the_completed_stage_returns_work_even_after_reclaim() {
    let mut rows = vec![verdict(1, "planned", "planned", "preflight", "accept")];
    let mut pre = view(&rows);
    pre["line"]["waits_on"] = json!([{"card":"other~bug~1","lane":"disputes"},
        {"card":"sample~bug~1","lane":"triage"},{"card":"other","lane":"build"}]);
    let mut note = pre.clone();
    note["history"] = json!([{"seq":2,"at":2,"actor":"writer","verb":"card_note",
        "event":{"verb":"card_note","card":"sample","note":"shipped"}}]);
    rows.push(change(3, "claim", "planned", "working"));
    rows.push(change(4, "release", "working", "planned"));
    let released = view(&rows);
    rows.push(change(5, "claim", "planned", "working"));
    rows.push(change(6, "submit", "working", "submitted"));
    rows.push(verdict(7, "submitted", "submitted", "review", "fix"));
    let mut partial = view(&rows);
    partial["line"]["waits_on"] = json!([{"card":"sample~second~1","lane":"review"}]);
    rows.push(repair());
    rows.push(change(10, "claim", "planned", "working"));
    result(
        &[pre, note, released, partial, view(&rows)],
        3,
        "returned",
        "back on build: review fix (sample~review~1)",
    );
}

#[test]
fn a_fresh_wait_reports_only_a_still_unclaimed_return() {
    let mut rows = vec![repair(), change(9, "edit", "planned", "planned")];
    result(
        &[view(&rows)],
        3,
        "returned",
        "back on build: review fix (sample~review~1)",
    );
    rows.push(change(10, "claim", "planned", "working"));
    let claimed = view(&rows);
    rows.push(change(11, "release", "working", "planned"));
    let released = view(&rows);
    rows.push(change(12, "claim", "planned", "working"));
    rows.push(change(13, "submit", "working", "submitted"));
    let submitted = view(&rows);
    let mut forced = repair();
    forced["verb"] = json!("force");
    forced["seq"] = json!(17);
    let mut manual = rows.clone();
    manual.extend([
        change(14, "force", "submitted", "planned"),
        change(15, "claim", "planned", "working"),
        change(16, "submit", "working", "submitted"),
        forced,
    ]);
    result(
        &[
            submitted.clone(),
            view(&manual[..manual.len() - 1]),
            view(&manual),
        ],
        3,
        "returned",
        "back on build: review fix (sample~review~1)",
    );
    let mut conflict = verdict(14, "submitted", "planned", "ship", "conflict");
    conflict["to"]["lane"] = json!("merge");
    rows.push(conflict);
    let merged = view(&rows);
    for reads in [
        vec![claimed, merged.clone()],
        vec![released, merged.clone()],
        vec![submitted, merged.clone()],
        vec![merged],
    ] {
        result(
            &reads,
            3,
            "returned",
            "back on merge: ship conflict (sample~ship~1)",
        );
    }
}

#[test]
fn a_later_submission_waits_through_review_until_the_work_ships() {
    let mut rows = vec![
        change(5, "submit", "working", "submitted"),
        repair(),
        change(9, "claim", "planned", "working"),
        change(10, "submit", "working", "submitted"),
    ];
    let submitted = view(&rows);
    rows.push(verdict(11, "submitted", "submitted", "review", "accept"));
    let reviewed = view(&rows);
    rows.push(verdict(12, "submitted", "shipped", "ship", "accept"));
    let mut shipped = view(&rows);
    result(
        &[submitted, reviewed, shipped.clone()],
        0,
        "shipped",
        "shipped on build",
    );
    result(
        &[view(&rows[..1]), shipped.clone()],
        0,
        "shipped",
        "shipped on build",
    );
    shipped["line"]["archived"] = json!({"at":13,"actor":"planner","reason":"done"});
    result(&[shipped], 0, "shipped", "shipped on build");
}

#[test]
fn cancellation_parking_and_direct_disputes_stop_the_wait_before_a_return() {
    let mut cancelled = view(&[change(1, "cancel", "planned", "cancelled")]);
    result(&[cancelled.clone()], 4, "stopped", "cancelled");
    cancelled["detail"]["standing"]["superseded"] =
        json!({"by":"next","actor":"writer","reason":"combined","at":1});
    result(&[cancelled], 4, "stopped", "cancelled, replaced by next");
    let mut parked = view(&[repair()]);
    parked["line"]["outside"] = json!([{"met":false,"parked":"planner","note":"hold\nhere"}]);
    result(&[parked], 4, "stopped", "parked by planner: hold here");
    let mut pre = view(&[verdict(1, "planned", "planned", "preflight", "fix")]);
    let bug = json!([{"card":"Sample~bug~2","lane":"disputes"}]);
    pre["line"]["waits_on"] = bug.clone();
    result(&[pre], 4, "stopped", "blocked by Sample~bug~2 on disputes");
    let mut row = repair();
    row["why"]["cap"] = json!({"counter":"rounds","cap":2,"bug":"Sample~bug~2"});
    let submit = change(7, "submit", "working", "submitted");
    let mut capped = view(&[submit.clone(), row]);
    capped["line"]["waits_on"] = bug;
    result(
        &[view(&[submit]), capped],
        4,
        "stopped",
        "blocked by Sample~bug~2 on disputes",
    );
}

#[test]
fn a_missing_card_gate_failed_read_or_changed_lineage_has_no_outcome() {
    let pending = view(&[change(4, "submit", "working", "submitted")]);
    let mut shipped = view(&[verdict(5, "submitted", "shipped", "ship", "accept")]);
    shipped["lineage"] = json!("restored");
    let mut gate = shipped.clone();
    gate["detail"]["role"] = json!({"kind":"preflight","pin":1});
    gate["detail"]["standing"] = json!({"kind":"judged","verdict":"accept"});
    let mut wrong = pending.clone();
    wrong["line"]["card"] = json!("other");
    let mut inconsistent = pending.clone();
    inconsistent["line"]["state"] = json!("shipped");
    let mut missing = pending.clone();
    missing.as_object_mut().unwrap().remove("transitions");
    let first = (200, pending.to_string());
    for (reads, why) in [
        (
            vec![(404, problem("no_such_card", "unknown id"))],
            "no_such_card",
        ),
        (vec![(200, gate.to_string())], "not a work card"),
        (
            vec![first.clone(), (500, problem("store", "read failed"))],
            "read failed",
        ),
        (
            vec![first.clone(), (200, shipped.to_string())],
            "lineage changed",
        ),
        (vec![(200, wrong.to_string())], "other"),
        (
            vec![(200, inconsistent.to_string())],
            "state and standing disagree",
        ),
        (
            vec![first.clone(), (200, missing.to_string())],
            "card transitions",
        ),
        (vec![first, (200, "{}".into())], "missing field"),
    ] {
        let out = wait(&reads, true);
        let (line, err) = text(&out);
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(line.is_empty(), "{line}");
        assert!(err.contains(why), "{err}");
    }
}

#[test]
fn help_gives_the_example_cost_and_exits() {
    for args in [vec!["card", "--help"], vec!["card", "wait", "--help"]] {
        let out = cm_command().args(args).output().unwrap();
        assert!(out.status.success());
        let help = text(&out).0;
        for word in [
            "cm card wait --card sample",
            "60 seconds",
            "0 shipped",
            "3 returned",
            "4 stopped",
        ] {
            assert!(help.contains(word), "{help}");
        }
    }
    let missing = cm_command().args(["card", "wait"]).output().unwrap();
    assert_eq!(missing.status.code(), Some(2));
    assert!(text(&missing).1.contains("--card"));
}
