use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Repo, err};

const REPO: &str = "example/widget";
const LOGIN: &str = "made-up-login";

fn green(source: &str) -> Value {
    json!({
        "id": 123, "run_number": 7, "run_attempt": 1,
        "repository": {"full_name": REPO}, "path": ".github/workflows/ci.yml",
        "event": "push", "head_branch": "main", "head_sha": source,
        "status": "completed", "conclusion": "success"
    })
}

fn running(source: &str) -> Value {
    let mut run = green(source);
    run["status"] = json!("in_progress");
    run["conclusion"] = Value::Null;
    run
}

type Reply = (u16, String);

fn runs(list: &[Value]) -> Reply {
    (
        200,
        json!({"total_count": list.len(), "workflow_runs": list}).to_string(),
    )
}

struct Decision {
    out: Output,
    calls: usize,
}

impl Decision {
    fn check(&self, version: &str, reuse: &str, reason: &str, calls: usize) {
        let log = err(&self.out);
        assert!(self.out.status.success(), "{log}");
        assert_eq!(
            self.out.stdout,
            format!("version={version}\nreuse={reuse}\n").as_bytes(),
            "{log}"
        );
        assert!(log.contains(reason), "{log} should contain {reason}");
        assert_eq!(self.calls, calls, "{log}");
    }
}

impl Repo {
    /// Serve each reply in turn, repeating the last until the command exits.
    fn release_ci(&self, tag: &str, commit: &str, wait: &str, replies: &[Reply]) -> Decision {
        let source = self.git(&["rev-parse", "origin/main"]);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::scope(|scope| {
            let server = scope.spawn(move || {
                let mut calls = 0;
                for connection in listener.incoming() {
                    let mut stream = connection.unwrap();
                    let headers: Vec<_> = BufReader::new(&stream)
                        .lines()
                        .map(Result::unwrap)
                        .take_while(|line| !line.is_empty())
                        .collect();
                    if headers.is_empty() {
                        break;
                    }
                    let path = headers[0].split_whitespace().nth(1).unwrap();
                    let url = reqwest::Url::parse(&format!("http://{addr}{path}")).unwrap();
                    let expected = format!("/repos/{REPO}/actions/workflows/ci.yml/runs");
                    assert_eq!(url.path(), expected);
                    let filters = [
                        ("event", "push"),
                        ("branch", "main"),
                        ("head_sha", source.as_str()),
                    ];
                    for (key, value) in filters {
                        let found = url.query_pairs().any(|(k, v)| k == key && v == value);
                        assert!(found, "missing {key}");
                    }
                    let auth = format!("authorization: Bearer {LOGIN}");
                    assert!(headers.iter().any(|line| line.eq_ignore_ascii_case(&auth)));
                    let (code, body) = &replies[calls.min(replies.len() - 1)];
                    calls += 1;
                    let length = body.len();
                    write!(
                        stream,
                        "HTTP/1.1 {code} X\r\ncontent-length: {length}\r\n\
                        connection: close\r\n\r\n{body}"
                    )
                    .unwrap();
                }
                calls
            });
            let out = Command::new(env!("CARGO_BIN_EXE_cm-ci"))
                .current_dir(self.dir())
                .env("GH_TOKEN", LOGIN)
                .args([
                    "release-ci",
                    tag,
                    commit,
                    REPO,
                    "--api",
                    &format!("http://{addr}"),
                    "--wait-seconds",
                    wait,
                ])
                .output()
                .unwrap();
            drop(TcpStream::connect(addr).unwrap());
            let calls = server.join().unwrap();
            assert!(!err(&out).contains(LOGIN));
            assert!(!String::from_utf8_lossy(&out.stdout).contains(LOGIN));
            Decision { out, calls }
        })
    }
}

#[test]
fn reuses_main_at_the_tag_or_the_source_of_the_version_tree() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let made = repo.preview(&source, "0.5.0");
    let commit = made["commit"].as_str().unwrap();
    // The tree is what counts, even when the commit message differs.
    let other = repo.git(&[
        "commit-tree",
        &format!("{commit}^{{tree}}"),
        "-p",
        &source,
        "-m",
        "Same tree",
    ]);
    for (version, at) in [
        ("0.4.0", source.as_str()),
        ("0.5.0", commit),
        ("0.5.0", other.as_str()),
    ] {
        repo.release_ci(
            &format!("cm-{version}"),
            at,
            "15",
            &[runs(&[green(&source)])],
        )
        .check(version, "yes", "reusing main CI run 123 attempt 1", 1);
    }
}

#[test]
fn waits_for_main_to_pass() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let replies = [runs(&[running(&source)]), runs(&[green(&source)])];
    repo.release_ci("cm-0.4.0", &source, "20", &replies).check(
        "0.4.0",
        "yes",
        "waiting for main CI run 123",
        2,
    );
}

#[test]
fn stops_at_the_wait_limit() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let start = Instant::now();
    repo.release_ci("cm-0.4.0", &source, "1", &[runs(&[running(&source)])])
        .check("0.4.0", "no", "wait reached 1s", 1);
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert!(start.elapsed() < Duration::from_secs(10));
}

#[test]
fn only_the_newest_run_and_its_latest_attempt_count() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let passed = green(&source);
    let mut failed = passed.clone();
    failed["conclusion"] = json!("failure");
    let mut cancelled = passed.clone();
    cancelled["conclusion"] = json!("cancelled");
    let mut newer = failed.clone();
    newer["run_number"] = json!(8);
    newer["id"] = json!(124);
    let mut retry = cancelled.clone();
    retry["run_attempt"] = json!(2);
    for (list, reason) in [
        (vec![failed], "123 attempt 1: failure"),
        (vec![cancelled], "123 attempt 1: cancelled"),
        (
            vec![passed.clone(), newer.clone()],
            "124 attempt 1: failure",
        ),
        (vec![newer, passed.clone()], "124 attempt 1: failure"),
        (
            vec![retry.clone(), passed.clone()],
            "123 attempt 2: cancelled",
        ),
    ] {
        repo.release_ci("cm-0.4.0", &source, "15", &[runs(&list)])
            .check("0.4.0", "no", reason, 1);
    }
    let mut third = passed;
    third["run_attempt"] = json!(3);
    repo.release_ci("cm-0.4.0", &source, "15", &[runs(&[third, retry])])
        .check("0.4.0", "yes", "123 attempt 3", 1);
}

#[test]
fn a_missing_or_unrelated_run_cannot_pass() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let no_match = |reply| {
        repo.release_ci("cm-0.4.0", &source, "15", &[reply]).check(
            "0.4.0",
            "no",
            "no matching ci.yml push to main",
            1,
        );
    };
    no_match(runs(&[]));
    for (key, value) in [
        ("head_sha", json!("a".repeat(40))),
        ("event", json!("pull_request")),
        ("event", json!("merge_group")),
        ("head_branch", json!("topic")),
        ("path", json!(".github/workflows/other.yml")),
        ("repository", json!({"full_name": "other/widget"})),
    ] {
        let mut unrelated = green(&source);
        unrelated[key] = value;
        no_match(runs(&[unrelated]));
    }
}

#[test]
fn unreadable_answers_run_ci_without_printing_the_login() {
    let repo = Repo::new();
    let source = repo.git(&["rev-parse", "HEAD"]);
    let mut echoed = green(&source);
    echoed["conclusion"] = json!(LOGIN);
    let mut malformed = green(&source);
    malformed["run_attempt"] = json!(LOGIN);
    for (reply, reason) in [
        ((500, LOGIN.to_owned()), "status 500"),
        ((200, LOGIN.to_owned()), "invalid workflow runs JSON"),
        (
            runs(&[malformed, green(&source)]),
            "invalid workflow runs JSON",
        ),
        (runs(&[echoed]), "no successful conclusion"),
        (
            (
                200,
                json!({"total_count": 2, "workflow_runs": [green(&source)]}).to_string(),
            ),
            "incomplete list",
        ),
    ] {
        repo.release_ci("cm-0.4.0", &source, "15", &[reply])
            .check("0.4.0", "no", reason, 1);
    }
}

#[test]
fn a_dependency_edit_in_either_cargo_file_needs_its_own_ci() {
    for (file, before, after) in [
        (
            "Cargo.toml",
            "other = { version = \"0.4.0\"",
            "other = { version = \"0.4.1\"",
        ),
        (
            "Cargo.lock",
            "name = \"alpha\"\nversion = \"0.4.0\"",
            "name = \"alpha\"\nversion = \"0.4.1\"",
        ),
    ] {
        let repo = Repo::new();
        let source = repo.git(&["rev-parse", "HEAD"]);
        let made = repo.preview(&source, "0.5.0");
        let commit = made["commit"].as_str().unwrap();
        repo.git(&["restore", "--source", commit, "Cargo.toml", "Cargo.lock"]);
        let text = std::fs::read_to_string(repo.dir().join(file)).unwrap();
        assert!(text.contains(before));
        repo.write(file, &text.replace(before, after));
        let changed = repo.commit("Also change a dependency");
        assert!(
            repo.cm_ci(&["check-tag", "cm-0.5.0", &changed])
                .status
                .success()
        );
        repo.release_ci("cm-0.5.0", &changed, "15", &[runs(&[green(&source)])])
            .check("0.5.0", "no", "tree differs", 0);
    }
}

#[test]
fn refuses_the_same_bad_tag_before_asking_github() {
    let repo = Repo::new();
    repo.write("src/main.rs", "fn main() { loop {} }\n");
    let changed = repo.commit("Change code");
    let refusal = repo.refused(&["check-tag", "cm-0.4.0", &changed]);
    let decision = repo.release_ci("cm-0.4.0", &changed, "15", &[runs(&[])]);
    assert_eq!(decision.calls, 0);
    assert_eq!(decision.out.status.code(), Some(1));
    assert!(decision.out.stdout.is_empty());
    assert_eq!(err(&decision.out), refusal);
}
