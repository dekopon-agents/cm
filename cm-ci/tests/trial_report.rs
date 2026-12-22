//! Synthetic Actions timings are fixtures for the procedure only.
#![allow(clippy::disallowed_methods)]

use std::io::Write;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

fn at(seconds: u64) -> String {
    format!("2026-01-01T00:{:02}:{:02}Z", seconds / 60, seconds % 60)
}

fn job(name: &str, start: u64, duration: u64) -> Value {
    let mut phases = vec!["Checkout", "Toolchain", "Cache", "Verify cache"];
    if !name.ends_with("_musl") {
        phases.extend(["Format", "Clippy", "Workspace tests", "GNU build", "Smoke"]);
    }
    if !name.ends_with("_host") {
        phases.push("musl link");
    }
    let mut cursor = start;
    let steps: Vec<_> = phases.into_iter().map(|phase| {
        let begin = cursor;
        cursor += match phase {
            "GNU build" => 3,
            "musl link" => 15,
            "Workspace tests" => 40,
            _ => 1,
        };
        json!({"name": phase, "conclusion": "success", "started_at": at(begin), "completed_at": at(cursor)})
    }).collect();
    json!({"name": name, "head_sha": "fixture", "run_attempt": 2, "conclusion": "success",
           "started_at": at(start), "completed_at": at(start+duration), "steps": steps})
}

fn fixture() -> Vec<Value> {
    let mut jobs = vec![
        job("seed_serial", 0, 90),
        job("seed_host", 0, 80),
        job("seed_musl", 0, 30),
    ];
    let mut ready = 90;
    for (pair, order) in [
        ("cold1", ["serial", "split"]),
        ("cold2", ["split", "serial"]),
        ("cold3", ["serial", "split"]),
        ("warm1", ["split", "serial"]),
        ("warm2", ["serial", "split"]),
        ("warm3", ["split", "serial"]),
    ] {
        for schedule in order {
            if schedule == "serial" {
                jobs.push(job(&format!("{pair}_serial"), ready + 2, 90));
                ready += 92;
            } else {
                jobs.push(job(&format!("{pair}_host"), ready + 4, 80));
                let wait = if pair == "warm1" { 70 } else { 8 };
                jobs.push(job(&format!("{pair}_musl"), ready + wait, 30));
                ready += 84.max(wait + 30);
            }
        }
    }
    jobs.reverse(); // API order isn't dependency order.
    jobs
}

fn report(jobs: Vec<Value>, success: bool) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cm-ci"))
        .args(["trial-report", "fixture", "2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let response = json!({"total_count": jobs.len(), "jobs": jobs});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(response.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let text = String::from_utf8(output.stdout).unwrap();
    assert_eq!(output.status.success(), success, "{text}");
    text
}

fn named<'a>(items: &'a mut [Value], name: &str) -> &'a mut Value {
    items.iter_mut().find(|item| item["name"] == name).unwrap()
}

#[test]
fn healthy_fixture_separates_queue_critical_path_and_runner_cost() {
    let text = report(fixture(), true);
    for expected in [
        "Library tests and doctests are inapplicable",
        "cold1_serial | success | 1 | 1 | 1 | 1 | 1 | 1 | 40 | 3 | 1 | 15 |",
        "cold1 (serial first) | serial | 92 | 90 | 2 | 90 |",
        "cold2 (split first) | split | 84 | 80 | 12 | 110 |",
        // Queueing the shorter job can put its completion last.
        "warm1 (split first) | split | 100 | 80 | 74 | 110 |",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    assert_eq!(text.matches("wall -8 s, runner +20 s").count(), 2);
}

#[test]
fn bad_phases_fail_even_under_successful_jobs() {
    for (name, phase, outcome) in [
        ("cold1_host", "Workspace tests", "failure"),
        ("cold2_musl", "musl link", "failure"),
        ("cold3_serial", "Smoke", "skipped"),
        ("cold1_host", "Clippy", "cancelled"),
        ("cold1_serial", "Verify cache", "failure"),
        ("cold1_serial", "GNU build", "missing"),
        ("cold2_serial", "musl link", "missing"),
    ] {
        let mut jobs = fixture();
        let steps = named(&mut jobs, name)["steps"].as_array_mut().unwrap();
        if outcome == "missing" {
            steps.retain(|s| s["name"] != phase);
        } else {
            named(steps, phase)["conclusion"] = json!(outcome);
        }
        let text = report(jobs, false);
        assert!(
            text.contains(&format!("{name} / {phase}: {outcome}")),
            "{text}"
        );
        assert!(text.contains("**cold**: only 2 of 3 complete pairs. No comparison."));
        assert!(text.contains("**warm**: 3 complete pairs."));
        assert_eq!(text.matches("Median paired change").count(), 1);
    }
}

#[test]
fn missing_cancelled_and_duplicate_jobs_fail_closed() {
    for problem in ["missing", "cancelled", "duplicate", "skipped", "failure"] {
        let mut jobs = fixture();
        let name = "warm3_serial";
        match problem {
            "missing" => jobs.retain(|j| j["name"] != name),
            "duplicate" => {
                let copy = named(&mut jobs, name).clone();
                jobs.push(copy);
            }
            _ => named(&mut jobs, name)["conclusion"] = json!(problem),
        }
        let text = report(jobs, false);
        assert!(text.contains(&format!("{name}: {problem}")));
        assert!(text.contains("**warm**: only 2 of 3 complete pairs. No comparison."));
    }
}

#[test]
fn stale_attempt_wrong_commit_and_invalid_times_cannot_complete_a_pair() {
    for (field, value) in [
        ("run_attempt", json!(1)),
        ("head_sha", json!("stale")),
        ("started_at", Value::Null),
        ("completed_at", json!(at(0))),
    ] {
        let mut jobs = fixture();
        named(&mut jobs, "warm3_serial")[field] = value;
        let text = report(jobs, false);
        assert!(text.contains("**warm**: only 2 of 3 complete pairs. No comparison."));
    }
}

#[test]
fn failed_seed_or_warm_restore_prevents_a_warm_conclusion() {
    let mut jobs = fixture();
    named(&mut jobs, "seed_host")["conclusion"] = json!("failure");
    let text = report(jobs, false);
    assert!(text.contains("seed_host: failure"));
    assert!(text.contains("**warm**: incomplete cache preparation. No comparison."));

    let mut jobs = fixture();
    let steps = named(&mut jobs, "warm1_musl")["steps"]
        .as_array_mut()
        .unwrap();
    named(steps, "Verify cache")["conclusion"] = json!("failure");
    let text = report(jobs, false);
    assert!(text.contains("warm1_musl / Verify cache: failure"));
    assert!(text.contains("**warm**: only 2 of 3 complete pairs. No comparison."));
}
