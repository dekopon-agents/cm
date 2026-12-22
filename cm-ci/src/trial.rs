//! Consume the Actions jobs endpoint for one attempt. The expected jobs and
//! phases come from the trial design, never from the set that happened to run.

use std::process::ExitCode;

use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const SETUP: &[&str] = &["Checkout", "Toolchain", "Cache", "Verify cache"];
const HOST: &[&str] = &["Format", "Clippy", "Workspace tests", "GNU build", "Smoke"];
const MUSL: &[&str] = &["musl link"];
const SERIAL: &[&str] = &["serial"];
const SPLIT: &[&str] = &["host", "musl"];

pub fn run(sha: &str, attempt: u64) -> ExitCode {
    let input: Value = match serde_json::from_reader(std::io::stdin().lock()) {
        Ok(input) => input,
        Err(error) => {
            println!("No comparison. Could not read Actions jobs: {error}");
            return ExitCode::FAILURE;
        }
    };
    let Some(jobs) = input["jobs"].as_array() else {
        println!("No comparison. Missing Actions jobs.");
        return ExitCode::FAILURE;
    };
    if input["total_count"] != jobs.len() {
        println!("No comparison. Incomplete jobs response.");
        return ExitCode::FAILURE;
    }
    if report(jobs, sha, attempt) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn timestamp(value: &Value) -> Option<i64> {
    Some(
        OffsetDateTime::parse(value.as_str()?, &Rfc3339)
            .ok()?
            .unix_timestamp(),
    )
}

fn interval(task: &Value) -> Option<(i64, i64)> {
    let start = timestamp(&task["started_at"])?;
    let end = timestamp(&task["completed_at"])?;
    (start <= end).then_some((start, end))
}

fn unique<'a>(tasks: &'a [Value], name: &str) -> Result<&'a Value, &'static str> {
    let mut matches = tasks.iter().filter(|t| t["name"] == name);
    let task = matches.next().ok_or("missing")?;
    if matches.next().is_some() {
        return Err("duplicate");
    }
    Ok(task)
}

fn status(task: &Value) -> &str {
    task["conclusion"]
        .as_str()
        .or_else(|| task["status"].as_str())
        .unwrap_or("missing conclusion")
}

#[derive(Default)]
struct Times {
    wall: i64,
    critical: i64,
    queue: i64,
    runner: i64,
}

struct Trial<'a> {
    jobs: &'a [Value],
    sha: &'a str,
    attempt: u64,
    // A schedule is eligible only when every job of its predecessor has ended.
    ready: Option<i64>,
    errors: Vec<String>,
}

impl Trial<'_> {
    fn phases(&mut self, job: &Value, name: &str, role: &str) {
        let steps = job["steps"].as_array().map_or(&[][..], Vec::as_slice);
        for &phase in SETUP.iter().chain(HOST).chain(MUSL) {
            if (role == "musl" && HOST.contains(&phase))
                || (role == "host" && MUSL.contains(&phase))
            {
                print!(" — |");
                continue;
            }
            let result = unique(steps, phase).and_then(|step| {
                if status(step) != "success" {
                    return Err(status(step));
                }
                interval(step).map(|(a, b)| b - a).ok_or("invalid time")
            });
            match result {
                Ok(seconds) => print!(" {seconds} |"),
                Err(problem) => {
                    print!(" {problem} |");
                    self.errors.push(format!("{name} / {phase}: {problem}"));
                }
            }
        }
        println!();
    }

    fn schedule(&mut self, pair: &str, roles: &[&str]) -> Option<Times> {
        let before = self.errors.len();
        let mut times = Times::default();
        let mut ends = Vec::new();
        for &role in roles {
            let name = format!("{pair}_{role}");
            let job = match unique(self.jobs, &name) {
                Ok(job) => job,
                Err(problem) => {
                    self.errors.push(format!("{name}: {problem}"));
                    continue;
                }
            };
            if job["head_sha"] != self.sha || job["run_attempt"] != self.attempt {
                self.errors.push(format!("{name}: wrong commit or attempt"));
                continue;
            }
            if status(job) != "success" {
                self.errors.push(format!("{name}: {}", status(job)));
            }
            print!("| {name} | {} |", status(job));
            self.phases(job, &name, role);
            let Some((start, end)) = interval(job) else {
                self.errors.push(format!("{name}: invalid job time"));
                continue;
            };
            ends.push(end);
            if pair == "seed" {
                continue;
            }
            let Some(ready) = self.ready.filter(|&t| t <= start) else {
                self.errors
                    .push(format!("{name}: missing or inconsistent predecessor time"));
                continue;
            };
            times.wall = times.wall.max(end - ready);
            times.queue += start - ready;
            times.critical = times.critical.max(end - start);
            times.runner += end - start;
        }
        self.ready = if ends.len() == roles.len() {
            ends.into_iter().max()
        } else {
            None
        };
        (before == self.errors.len()).then_some(times)
    }
}

fn report(jobs: &[Value], sha: &str, attempt: u64) -> bool {
    let mut trial = Trial {
        jobs,
        sha,
        attempt,
        ready: None,
        errors: vec![],
    };
    println!("\n### Phases (seconds)\n");
    println!(
        "Workspace tests cover unit and integration tests for cm and cm-ci. Library tests and doctests are inapplicable (no library target).\n"
    );
    print!("| Job | Result |");
    for phase in SETUP.iter().chain(HOST).chain(MUSL) {
        print!(" {phase} |");
    }
    println!(
        "\n|---|---|{}",
        "---|".repeat(SETUP.len() + HOST.len() + MUSL.len())
    );
    let seeded = trial
        .schedule("seed", &["serial", "host", "musl"])
        .is_some();
    let mut rows = Vec::new();
    let mut results = Vec::new();
    let mut serial_first = true;
    for stratum in ["cold", "warm"] {
        let mut wall = Vec::new();
        let mut runner = Vec::new();
        for number in 1..=3 {
            let pair = format!("{stratum}{number}");
            let (serial, split) = if serial_first {
                (trial.schedule(&pair, SERIAL), trial.schedule(&pair, SPLIT))
            } else {
                let split = trial.schedule(&pair, SPLIT);
                (trial.schedule(&pair, SERIAL), split)
            };
            let order = if serial_first {
                "serial first"
            } else {
                "split first"
            };
            serial_first = !serial_first;
            for (label, schedule) in [("serial", &serial), ("split", &split)] {
                let values = match schedule {
                    Some(t) => format!("{} | {} | {} | {}", t.wall, t.critical, t.queue, t.runner),
                    None => "incomplete | — | — | —".to_owned(),
                };
                rows.push(format!("| {pair} ({order}) | {label} | {values} |"));
            }
            if let (Some(a), Some(b)) = (serial, split) {
                wall.push(b.wall - a.wall);
                runner.push(b.runner - a.runner);
            }
        }
        if wall.len() < 3 {
            results.push(format!(
                "**{stratum}**: only {} of 3 complete pairs. No comparison.",
                wall.len()
            ));
        } else if stratum == "warm" && !seeded {
            results.push("**warm**: incomplete cache preparation. No comparison.".to_owned());
        } else {
            wall.sort_unstable();
            runner.sort_unstable();
            results.push(format!("**{stratum}**: 3 complete pairs. Median paired change (split minus serial): wall {:+} s, runner {:+} s.", wall[1], runner[1]));
        }
    }
    println!("\n### Matched schedules (seconds)\n");
    println!("| Pair | Schedule | Wall | Critical path | Queue (sum) | Runner (sum) |");
    println!("|---|---|---|---|---|---|\n{}", rows.join("\n"));
    if !trial.errors.is_empty() {
        println!("\n### Incomplete trial\n");
        for error in &trial.errors {
            println!("- {error}");
        }
    }
    println!("\n{}", results.join("\n\n"));
    trial.errors.is_empty()
}
