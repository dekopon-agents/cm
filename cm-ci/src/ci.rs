//! Can a release use the CI run for its source on main?

use std::fmt;
use std::time::Duration;

use reqwest::{Client, StatusCode, Url};
use serde::Deserialize;
use tokio::time::{Instant, sleep_until, timeout_at};

use crate::registry::Chain;
use crate::version::Tag;
use crate::{Git, Unstarted, http, version};

pub const LIMIT: u64 = 15 * 60;
const MAX_POLLS: u32 = 90;
const MAX_MIB: usize = 4;

#[derive(Deserialize)]
struct Runs {
    total_count: usize,
    workflow_runs: Vec<Run>,
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    run_number: u64,
    run_attempt: u64,
    repository: Repository,
    path: String,
    event: String,
    head_branch: String,
    head_sha: String,
    status: String,
    conclusion: Option<String>,
}

#[derive(Deserialize)]
struct Repository {
    full_name: String,
}

impl fmt::Display for Run {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "main CI run {} attempt {}", self.id, self.run_attempt)
    }
}

/// Each of these leaves the tag valid. The release runs CI itself.
enum Fallback {
    Source(version::Refusal),
    NoToken,
    InvalidToken,
    Unstarted(Unstarted),
    Request(reqwest::Error),
    Status(StatusCode),
    TooLarge,
    Json(serde_json::Error),
    Incomplete,
    NoRun,
    Unsuccessful(Box<Run>),
    Timeout(Duration),
}

impl fmt::Display for Fallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Source(error) => write!(f, "{error}"),
            Self::NoToken => f.write_str("GH_TOKEN is not set"),
            Self::InvalidToken => f.write_str("GH_TOKEN is not valid Unicode"),
            Self::Unstarted(error) => write!(f, "{error}"),
            Self::Request(error) => write!(f, "could not read GitHub's answer: {}", Chain(error)),
            Self::Status(status) => write!(f, "GitHub returned status {status}"),
            Self::TooLarge => write!(f, "GitHub's answer exceeds {MAX_MIB} MiB"),
            // A decoder's message can quote the response body.
            Self::Json(error) => write!(
                f,
                "invalid workflow runs JSON ({:?} error at line {} column {})",
                error.classify(),
                error.line(),
                error.column()
            ),
            Self::Incomplete => f.write_str("GitHub returned an incomplete list of runs"),
            Self::NoRun => f.write_str("no matching ci.yml push to main for this source"),
            Self::Unsuccessful(run) => {
                // Only print known conclusions. The response could echo the request.
                let why = run
                    .conclusion
                    .as_deref()
                    .filter(|value| {
                        matches!(
                            *value,
                            "failure"
                                | "cancelled"
                                | "timed_out"
                                | "skipped"
                                | "neutral"
                                | "stale"
                                | "action_required"
                        )
                    })
                    .unwrap_or("no successful conclusion");
                write!(f, "{run}: {why}")
            }
            Self::Timeout(wait) => write!(f, "main CI wait reached {wait:?}"),
        }
    }
}

pub fn reuse(git: &Git, tag: &Tag<'_>, api: &Url, repo: &str, wait: Duration) -> &'static str {
    match passed(git, tag, api, repo, wait) {
        Ok(run) => {
            eprintln!("cm-ci: reusing {run} for {}", run.head_sha);
            "yes"
        }
        Err(why) => {
            eprintln!("cm-ci: {why}. Running CI on the tag");
            "no"
        }
    }
}

fn passed(
    git: &Git,
    tag: &Tag<'_>,
    api: &Url,
    repo: &str,
    wait: Duration,
) -> Result<Run, Fallback> {
    let source = tag.source(git).map_err(Fallback::Source)?;
    let token = match std::env::var("GH_TOKEN") {
        Ok(token) if !token.trim().is_empty() => token,
        Ok(_) | Err(std::env::VarError::NotPresent) => return Err(Fallback::NoToken),
        Err(std::env::VarError::NotUnicode(_)) => return Err(Fallback::InvalidToken),
    };
    let (client, runtime) = http().map_err(Fallback::Unstarted)?;
    let base = api.as_str().trim_end_matches('/');
    let url = format!(
        "{base}/repos/{repo}/actions/workflows/ci.yml/runs?event=push&branch=main&head_sha={source}&per_page=100"
    );
    eprintln!("cm-ci: checking ci.yml on main at {source}");
    runtime.block_on(poll(&client, &url, &token, repo, source, wait))
}

async fn poll(
    client: &Client,
    url: &str,
    token: &str,
    repo: &str,
    source: &str,
    wait: Duration,
) -> Result<Run, Fallback> {
    let deadline = Instant::now() + wait;
    let interval = (wait / MAX_POLLS).max(Duration::from_secs(1));
    let mut latest = None;
    while Instant::now() < deadline {
        let runs = timeout_at(deadline, read(client, url, token))
            .await
            .map_err(|_| Fallback::Timeout(wait))??;
        if runs.total_count != runs.workflow_runs.len() {
            return Err(Fallback::Incomplete);
        }
        // Run numbers increase per workflow. Re-running keeps the number and advances the attempt.
        let order = |run: &Run| (run.run_number, run.run_attempt);
        let run = runs
            .workflow_runs
            .into_iter()
            .filter(|run| {
                run.repository.full_name.eq_ignore_ascii_case(repo)
                    && run.path == ".github/workflows/ci.yml"
                    && run.event == "push"
                    && run.head_branch == "main"
                    && run.head_sha == source
            })
            .max_by_key(order)
            .ok_or(Fallback::NoRun)?;
        if latest.is_some_and(|seen| order(&run) < seen) {
            return Err(Fallback::Incomplete);
        }
        match (run.status.as_str(), run.conclusion.as_deref()) {
            ("completed", Some("success")) => return Ok(run),
            ("queued" | "requested" | "waiting" | "pending" | "in_progress", None) => {
                if latest != Some(order(&run)) {
                    eprintln!("cm-ci: waiting for {run}");
                    latest = Some(order(&run));
                }
                sleep_until(deadline.min(Instant::now() + interval)).await;
            }
            _ => return Err(Fallback::Unsuccessful(Box::new(run))),
        }
    }
    Err(Fallback::Timeout(wait))
}

async fn read(client: &Client, url: &str, token: &str) -> Result<Runs, Fallback> {
    let mut response = client
        .get(url)
        .bearer_auth(token)
        .send()
        .await
        .map_err(Fallback::Request)?;
    if response.status() != StatusCode::OK {
        return Err(Fallback::Status(response.status()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Fallback::Request)? {
        if body.len() + chunk.len() > MAX_MIB * 1024 * 1024 {
            return Err(Fallback::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(Fallback::Json)
}
