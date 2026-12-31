//! `cm work` against a stand-in API inside the test and a stand-in worker command (a shell
//! script), and `cm work --resend` against each answer the API can give.

#![allow(clippy::disallowed_methods)]

#[path = "work/change.rs"]
mod change;
mod common;
#[path = "work/leftovers.rs"]
mod leftovers;
#[path = "work/operator.rs"]
mod operator;
#[path = "work/shape.rs"]
mod shape;
#[path = "work/supervision.rs"]
mod supervision;

use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::*;
use serde_json::{Value, json};

/// A claim reply for card `card-1` of epoch `demo` as `claim`, of `kind`, with its lease
/// ending at `lease`: a work card on `card/demo/card-1` from `base`, or a gate card judging
/// `base`.
fn reply(kind: &str, claim: &str, base: &str, lease: u64) -> Value {
    let mut reply = json!({"kind": "claimed", "repeated": false, "claim": claim, "card": "card-1",
        "card_kind": kind, "target": {"repository": "o/r", "branch": "card/demo/card-1",
            "base": {"from": "client", "commit": base}},
        "generation": 1, "lease_until": lease, "packet": "Do the work.\n",
        "pins": [{"reference": format!("cmrn:demo:card/card-1@{base}"), "hash": "00"}]});
    if kind != "work" && kind != "bug" {
        reply["card"] = json!(format!("card-1~{kind}~1"));
        reply["judges"] = json!({"kind": "commit", "commit": base});
    }
    reply
}

const ACCEPT: &str = r#"echo '{"type":"item.completed","item":{"id":"one","type":"command_execution","exit_code":0}}'
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json"#;

const FAR: u64 = 4_000_000_000;

/// A write's answer with a receipt of `kind`, spelt as the document gives it.
fn receipt(kind: &str) -> String {
    let receipt = match kind {
        "asked" => json!({"kind": kind, "card": "card-1", "bug": "card-1~bug~1"}),
        "submitted" => json!({"kind": kind, "card": "card-1", "submission": 1}),
        "judged" => json!({"kind": kind, "card": "card-1", "verdict": "accept"}),
        _ => json!({"kind": kind, "card": "card-1"}),
    };
    json!({"repeated": false, "receipt": receipt, "opened": []}).to_string()
}

/// A stand-in that answers every claim with `claimed`, and every other call with `report`'s
/// answer when it gives one, otherwise as the service does: registrations and results by its
/// rules, a release or an ask with a receipt.
fn api(
    claimed: Value,
    report: impl Fn(&Request, usize) -> Option<(u16, String)> + Send + 'static,
) -> StandIn {
    api_with_claims(move |_| claimed.to_string(), report)
}

fn api_with_claims(
    claim: impl Fn(&Request) -> String + Send + 'static,
    report: impl Fn(&Request, usize) -> Option<(u16, String)> + Send + 'static,
) -> StandIn {
    let store = std::sync::Mutex::new(Store::default());
    let runs = RunStore::default();
    StandIn::start(move |req, n| {
        if req.path.ends_with("/claims") {
            return (200, claim(req));
        }
        if let Some(answer) = report(req, n) {
            return answer;
        }
        if req.path.starts_with("/v1/epochs/demo/runs") {
            return runs.answer(req);
        }
        if let Some(answer) = store.lock().unwrap().answer(req) {
            return answer;
        }
        match req.path.rsplit('/').next() {
            Some("release") => (200, receipt("released")),
            _ => (200, receipt("asked")),
        }
    })
}

/// The work token of `lane` and a fresh worktree whose main holds `files`.
fn scene(dir: &Path, lane: &str, files: &[(&str, &str)]) -> (PathBuf, PathBuf, String) {
    let work = repository(dir, files);
    let base = sh(&work, &["rev-parse", "HEAD"]);
    let tokens = dir.join("tokens");
    token(&tokens, "demo", "work", Some(lane));
    (work, tokens, base)
}

fn records(tokens: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(tokens.join("state/cm/spend.jsonl")).unwrap();
    assert!(text.ends_with('\n'));
    text.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

const FILES: &[(&str, &str)] = &[(".gitignore", "/target/\n"), ("src.txt", "a\n")];

#[test]
fn manual_merge_work_claim_and_submit_are_refused_before_contacting_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "merge", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let tree = work.to_str().unwrap();
    for args in [
        vec!["work", "--lane", "merge"],
        vec![
            "work",
            "--lane",
            "MERGE",
            "--card",
            "card-1",
            "--worktree",
            tree,
        ],
        vec![
            "work",
            "--lane",
            "merge",
            "--launch",
            "launch-1",
            "--worktree",
            tree,
            "--",
            "true",
        ],
        vec!["claim", "--lane", "merge"],
        vec![
            "claim",
            "--lane",
            "merge",
            "--card",
            "card-1",
            "--launch",
            "launch-1",
            "--worktree",
            tree,
        ],
        vec![
            "submit", "--lane", "merge", "--claim", "claim-1", "--commit", &base,
        ],
    ] {
        let out = cm(
            &api.url,
            &tokens,
            &[&["--epoch", "demo"][..], &args].concat(),
        );
        assert!(!out.status.success(), "{args:?}");
        assert!(
            text(&out)
                .1
                .contains("only `cm run --loop` starts merge work"),
            "{args:?} {:?}",
            text(&out)
        );
        assert!(api.requests().is_empty());
        assert!(!work.join(".cm/claim.json").exists());
    }
}

#[test]
fn only_ship_gates_offer_and_report_conflict() {
    for kind in ["ship", "review", "preflight"] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "ship", FILES);
        let api = api(reply(kind, "claim-1", &base, FAR), |req, _| {
            req.path
                .ends_with("/result")
                .then(|| (200, receipt("judged")))
        });
        let out = run(
            (&api.url, &tokens),
            &work,
            "ship",
            &[],
            r#"printf '{"verdict":"conflict","findings":[],"blocked":null}' > .cm/result.json"#,
            &[],
            None,
        );
        let schema: Value =
            serde_json::from_slice(&std::fs::read(work.join(".cm/result.schema.json")).unwrap())
                .unwrap();
        let words = &schema["properties"]["verdict"]["enum"];
        let sent = results(&api);
        assert_eq!(sent.len(), 1);
        if kind == "ship" {
            assert!(out.status.success(), "{:?}", text(&out));
            assert_eq!(words, &json!(["accept", "fix", "conflict"]));
            assert!(sent[0].path.ends_with("/result"));
            assert_eq!(sent[0].json()["verdict"], "conflict");
        } else {
            assert!(!out.status.success(), "{:?}", text(&out));
            assert_eq!(words, &json!(["accept", "fix"]));
            assert!(sent[0].path.ends_with("/release"));
            assert!(
                sent[0].json()["reason"]
                    .as_str()
                    .unwrap()
                    .contains("only a ship claim")
            );
        }
    }
}

fn direct_scene(dir: &Path, lane: &str) -> (PathBuf, PathBuf, String) {
    scene(dir, lane, &[FILES, &[DIRECT_GRANT]].concat())
}

/// `cm work` on `lane` for card-1 as launch-1 in `work`, with `more` options, up to the `--`
/// before the worker's command, run by `wrapper` (a program that runs its arguments) when it
/// names one. The call names the API and the token folder as `(url, tokens)`.
fn cm_work(
    wrapper: &[&str],
    (url, tokens): (&str, &Path),
    work: &Path,
    lane: &str,
    more: &[&str],
) -> Command {
    let cm = env!("CARGO_BIN_EXE_cm");
    let mut command = match wrapper {
        [] => Command::new(cm),
        [program, args @ ..] => {
            let mut command = Command::new(program);
            command.args(args).arg(cm);
            command
        }
    };
    command
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .env("XDG_STATE_HOME", tokens.join("state"))
        .env("XDG_CONFIG_HOME", tokens.join("operator-config"))
        .args(["--epoch", "demo", "work", "--lane", lane])
        .args(["--launch", "launch-1", "--card", "card-1", "--worktree"])
        .arg(work)
        .args(more)
        .arg("--");
    command
}

/// `cm work` on `lane` for card-1 as launch-1 in `work`, with `more` options, running
/// `script` by `sh -c`, with `env` added and `bin` first on `PATH` when given. Each call names
/// the API and the token folder as `(url, tokens)`.
fn run(
    api: (&str, &Path),
    work: &Path,
    lane: &str,
    more: &[&str],
    script: &str,
    env: &[(&str, &str)],
    bin: Option<&Path>,
) -> Output {
    let mut command = cm_work(&[], api, work, lane, more);
    command.envs(env.iter().copied());
    if let Some(bin) = bin {
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        command.env("PATH", path);
    }
    command.args(["sh", "-c", script]).output().unwrap()
}

/// A `git` and a `gh` that fail as they do without a network once the work is done: `git` its
/// first `fetches` fetches, `gh` its first list. Each fetch then is a line of `fetches`.
fn offline(dir: &Path, fetches: usize) -> PathBuf {
    let bin = forge(
        dir,
        &format!(
            "[ $call != list ] || [ $(grep -c '/pulls --method GET ' '{}') -gt 1 ] || exit 1\n{OPENS_ONE}",
            dir.join("gh.log").display()
        ),
    );
    let log = dir.join("fetches");
    tool(
        &bin,
        "git",
        &format!(
            r#"PATH="${{PATH#*:}}"
if [ -f "$2/.cm/result.json" ]; then case " $* " in *" fetch "*)
    echo fetch >> '{log}'
    if [ "$(grep -c . '{log}')" -le {fetches} ]; then echo 'could not resolve host' >&2; exit 128; fi
esac; fi
exec git "$@""#,
            log = log.display()
        ),
    );
    bin
}

const CHANGES: &str = r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#;

/// A finished build outlasts a network that fails as it submits: the reads before the push are
/// made again, and the work is submitted by the worker that did it.
#[test]
fn a_finished_result_waits_for_the_network_before_its_push() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = offline(dir.path(), 1);
    let api_at = (api.url.as_str(), tokens.as_path());
    let out = run(api_at, &work, "lane-a", &[], CHANGES, &[], Some(&bin));
    assert!(out.status.success(), "{:?}", text(&out));
    let stderr = text(&out).1;
    assert!(
        stderr.contains("could not resolve host; trying again in 1s"),
        "{stderr}"
    );
    let sent = results(&api);
    assert_eq!(sent.len(), 1, "{stderr}");
    assert!(sent[0].path.ends_with("/result"));
    assert_eq!(sent[0].json()["revision"]["kind"], "pull");
    let claims = api
        .requests()
        .iter()
        .filter(|r| r.path.ends_with("/claims"))
        .count();
    assert_eq!(claims, 1);
}

/// Only a pull-request card's failed command is tried again: not a direct card's fetch, nor an
/// answer from the forge that cm refuses.
#[test]
fn a_direct_cards_fetch_and_an_unreadable_forge_answer_stop_at_once() {
    for direct in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let (bin, more, log, why) = if direct {
            let bin = offline(dir.path(), 1);
            (bin, &["--direct"][..], "fetches", "could not resolve host")
        } else {
            let bin = forge(dir.path(), "echo '<html>'");
            (bin, &[][..], "gh.log", "its answer does not read")
        };
        let api_at = (api.url.as_str(), tokens.as_path());
        let out = run(api_at, &work, "lane-a", more, CHANGES, &[], Some(&bin));
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{:?}", text(&out));
        assert!(sent[0].path.ends_with("/release"));
        let body = sent[0].json();
        assert!(body["reason"].as_str().unwrap().contains(why), "{body}");
        let reads = std::fs::read_to_string(dir.path().join(log)).unwrap();
        assert_eq!(reads.lines().count(), 1, "{reads}");
    }
}

/// A worker can force past Git's ignore rules. Neither push takes the claim's own files.
#[test]
fn a_commit_of_the_claims_own_files_is_given_back_before_either_push() {
    let settings = r#"echo '{"env":{"TOKEN":"made-up"}}' > .cm/claude-settings.json"#;
    for (more, make, file) in [
        (&["--direct"][..], ":", "packet.md"),
        (&[], ":", "packet.md"),
        (&["--direct"], settings, "claude-settings.json"),
        (&[], settings, "claude-settings.json"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
        let refs = || sh(&work, &["ls-remote", "origin"]);
        let before = refs();
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let bin = forge(dir.path(), OPENS_ONE);
        let script = format!("{make} && git add --force .cm/{file} && {CHANGES}");
        let api_at = (api.url.as_str(), tokens.as_path());
        let out = run(api_at, &work, "lane-a", more, &script, &[], Some(&bin));
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{:?}", text(&out));
        let body = sent[0].json();
        let reason = body["reason"].as_str().unwrap();
        assert!(reason.contains("holds the claim's own files"), "{reason}");
        assert_eq!(refs(), before, "{more:?} {file}");
    }
}

/// The reads stop ten minutes before the lease ends, which leaves time to give the card back.
#[test]
fn a_finished_result_stops_waiting_ten_minutes_before_its_lease_ends() {
    let began = std::time::Instant::now();
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let now = || {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    // Longer on a slow machine, by what the test took to reach the claim, so that the worker
    // still finishes before its cutoff.
    let lease = std::sync::Arc::new(std::sync::OnceLock::new());
    let claimed = lease.clone();
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let end = *claimed.get_or_init(|| now() + 610 + 4 * began.elapsed().as_secs());
            return (200, reply("work", "claim-1", &base, end).to_string());
        }
        (200, receipt("released"))
    });
    let bin = offline(dir.path(), 1000);
    let api_at = (api.url.as_str(), tokens.as_path());
    let out = run(api_at, &work, "lane-a", &[], CHANGES, &[], Some(&bin));
    let ended = now();
    let sent = results(&api);
    assert_eq!(sent.len(), 1, "{:?}", text(&out));
    assert!(sent[0].path.ends_with("/release"));
    let body = sent[0].json();
    assert!(
        body["reason"]
            .as_str()
            .unwrap()
            .contains("could not resolve host"),
        "{body}"
    );
    let fetches = std::fs::read_to_string(dir.path().join("fetches")).unwrap();
    assert!(fetches.lines().count() >= 2, "{:?}", text(&out));
    let lease = *lease.get().unwrap();
    assert!(ended < lease, "gave up at {ended}, lease until {lease}");
}

/// A card cancelled after its harness ended is not published, not even when the network returns.
#[test]
fn a_card_cancelled_while_its_fetch_waits_is_never_pushed() {
    cancelled_before_its_push("fetch", &[]);
}

#[test]
fn a_card_cancelled_while_its_pull_request_read_waits_is_never_pushed() {
    cancelled_before_its_push("list", &[]);
}

/// A direct card's fetch is made once, so the cancellation comes during it.
#[test]
fn a_direct_card_cancelled_during_its_fetch_is_never_pushed() {
    cancelled_before_its_push("none", &["--direct"]);
}

/// Cancels the card once the read `down` has failed. That read then works again, so only the
/// cancellation keeps the work from being pushed.
fn cancelled_before_its_push(down: &str, more: &[&str]) {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let status = dir.path().join("launch-1.setup.json");
    let marker = status.with_extension("cancelled");
    let shown = marker.display();
    let bin = forge(
        dir.path(),
        &format!("[ $call != {down} ] || [ -f '{shown}' ] || exit 1\n{OPENS_ONE}"),
    );
    let fetch = match down {
        "fetch" => format!("[ -f '{shown}' ] || exit 128"),
        "none" => format!("touch '{shown}'"),
        _ => ":".to_owned(),
    };
    tool(
        &bin,
        "git",
        &format!(
            r#"PATH="${{PATH#*:}}"
if [ -f "$2/.cm/result.json" ]; then case " $* " in *" fetch "*) {fetch} ;; esac; fi
exec git "$@""#
        ),
    );
    let refs = || sh(&work, &["ls-remote", "origin"]);
    let before = refs();
    let more = [more, &["--setup-status", status.to_str().unwrap()]].concat();
    let mut cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &more)
        .env("CM_RUN_WORKER_LAUNCH", "launch-1")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .args(["sh", "-c", CHANGES])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut stderr = String::new();
    for line in std::io::BufReader::new(cm.stderr.take().unwrap()).lines() {
        let line = line.unwrap();
        if line.contains("trying again in") {
            std::fs::write(&marker, "").unwrap();
        }
        stderr.push_str(&line);
        stderr.push('\n');
    }
    assert!(cm.wait().unwrap().success(), "{down}: {stderr}");
    assert!(stderr.contains("card cancelled"), "{down}: {stderr}");
    assert_eq!(
        stderr.contains("trying again in"),
        down != "none",
        "{stderr}"
    );
    assert!(results(&api).is_empty(), "{down}: {stderr}");
    assert_eq!(refs(), before, "{down}: {stderr}");
    let forge_calls = std::fs::read_to_string(dir.path().join("gh.log")).unwrap_or_default();
    assert!(!forge_calls.contains("POST"), "{forge_calls}");
    assert!(work.join(".cm/result.json").exists());
    let source = std::fs::read_to_string(work.join("src.txt")).unwrap();
    assert_eq!(source, "change\n");
}

/// `cm work --resend` in `work`, with a patience of two seconds.
fn resend(url: &str, tokens: &Path, work: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .env("XDG_STATE_HOME", tokens.join("state"))
        .env("CM_PATIENCE_SECONDS", "2")
        .args(["work", "--resend", "--worktree"])
        .arg(work)
        .output()
        .unwrap()
}

/// A folder holding `gh` as [`REST`] and `script`, which logs every call to `gh.log` beside it.
fn forge(dir: &Path, script: &str) -> PathBuf {
    let bin = dir.join("bin");
    let log = dir.join("gh.log");
    tool(
        &bin,
        "gh",
        &format!("echo \"$*\" >> '{}'\n{REST}{script}", log.display()),
    );
    bin
}

fn log_grant_reads(dir: &Path, bin: &Path) {
    let log = dir.join("grant-read");
    tool(
        bin,
        "git",
        &format!(
            "case \"$*\" in *{}*) touch '{}' ;; esac\nPATH=\"${{PATH#*:}}\" exec git \"$@\"",
            DIRECT_GRANT.0,
            log.display()
        ),
    );
}

fn results(api: &StandIn) -> Vec<Request> {
    api.workflow()
        .into_iter()
        .filter(|r| !r.path.ends_with("/claims"))
        .collect()
}

fn last_line(out: &Output) -> String {
    text(out).1.lines().last().unwrap_or_default().to_owned()
}

/// Whether the process `pid` still ran five seconds on, killing it if it did, so a test leaves
/// nothing running. A process killed with its group is gone once its new parent reaps it,
/// which on a loaded machine can come after `cm` has exited.
fn ended(pid: &str) -> bool {
    let start = std::time::Instant::now();
    while alive(pid) && start.elapsed().as_secs() < 5 {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    let still = alive(pid);
    if still {
        Command::new("kill")
            .args(["-9", pid.trim()])
            .status()
            .unwrap();
    }
    still
}

/// Whether a process still runs: `kill -0` succeeds.
fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// A submission, a worker that left its changes uncommitted, the packet on standard input, the
/// output passed through and copied nowhere, the last usage line, and a process the command
/// left behind killed with its group, even when the worker exits 1.
#[test]
fn a_work_card_is_claimed_worked_and_submitted_after_exit_one() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), OPENS_ONE);
    log_grant_reads(dir.path(), &bin);
    let script = r#"cat > .cm/seen
(sleep 60 2>/dev/null & echo $! > .cm/left)
echo 'the card'"'"'s work' > src.txt
echo '{"usage":{"input_tokens":9,"cached_input_tokens":9,"output_tokens":9}}'
echo '{"type":"turn.completed","usage":{"input_tokens":5,"cached_input_tokens":2,"output_tokens":3,"reasoning_output_tokens":1}}'
echo 'not json'
printf '{"summary":"Change src\\n\\nTested by hand."}' > .cm/result.json
exit 1"#;
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        script,
        &[],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(
        api.requests()
            .iter()
            .all(|req| !req.path.ends_with("/notes"))
    );
    assert!(!dir.path().join("grant-read").exists());
    assert_eq!(
        std::fs::read_to_string(work.join(".cm/seen")).unwrap(),
        "Do the work.\n"
    );
    let left = std::fs::read_to_string(work.join(".cm/left")).unwrap();
    assert!(!ended(&left), "what the command left was not killed");
    assert!(
        text(&out).0.contains("\"turn.completed\""),
        "{:?}",
        text(&out)
    );
    assert!(text(&out).0.contains("\nnot json\n"), "{:?}", text(&out));
    assert!(!work.join(".cm/output.jsonl").exists());
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    let body = sent[0].json();
    assert_eq!(body["kind"], "submission");
    assert_eq!(
        body["usage"],
        json!({"input_tokens": 5, "cached_input_tokens": 2, "output_tokens": 3})
    );
    let pushed = sh(
        &dir.path().join("origin.git"),
        &["rev-parse", "refs/heads/card/demo/card-1"],
    );
    assert_eq!(origin_main(&work), base);
    assert_eq!(body["revision"]["head"], pushed.as_str());
    assert_eq!(
        body["revision"]["pull"],
        "https://forge.example.invalid/o/r/pull/1"
    );
    assert_eq!(
        sh(&work, &["log", "-1", "--format=%B", &pushed]),
        "Change src\n\nTested by hand."
    );
    assert_eq!(
        sh(&work, &["show", &format!("{pushed}:src.txt")]),
        "the card's work"
    );
}

#[test]
fn a_long_claude_result_submits_usage() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), OPENS_ONE);
    let line = json!({"type": "result", "result": "x".repeat(100_000), "usage": {
        "input_tokens": 2, "cache_creation_input_tokens": 7775,
        "cache_read_input_tokens": 12003, "output_tokens": 4, "service_tier": "standard"
    }});
    let fixture = dir.path().join("worker-output");
    std::fs::write(&fixture, format!("{line}\n")).unwrap();
    let script = r#"cat "$FIXTURE" || exit 1
echo changed > src.txt
printf '{"summary":"Change src"}' > .cm/result.json"#;
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        script,
        &[("FIXTURE", fixture.to_str().unwrap())],
        Some(&bin),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stored = api
        .requests()
        .into_iter()
        .find(|r| r.path.ends_with("/runs"))
        .unwrap()
        .json();
    assert_eq!(stored["pins"], reply("work", "claim-1", &base, FAR)["pins"]);
    assert_eq!(stored["record"], line);
    assert_eq!(stored["input_tokens"], 19780);
    assert_eq!(stored["cached_input_tokens"], 12003);
    assert_eq!(stored["cache_write_input_tokens"], 7775);
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    let body = sent[0].json();
    assert_eq!(body["kind"], "submission");
    assert_eq!(
        body["usage"],
        json!({"input_tokens": 19780, "cached_input_tokens": 12003, "output_tokens": 4})
    );
}

#[test]
fn usage_lines_at_and_over_the_limit_are_passed_through() {
    const LIMIT: usize = 16 * 1024 * 1024;
    let prefix =
        r#"{"usage":{"input_tokens":3,"cached_input_tokens":2,"output_tokens":1},"result":""#;
    let suffix = "\"}\n";
    for (size, expected) in [(LIMIT, Some(3)), (LIMIT + 1, None)] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let fixture = dir.path().join("worker-output");
        let mut line = Vec::with_capacity(size);
        line.extend_from_slice(prefix.as_bytes());
        line.resize(size - suffix.len(), b'x');
        line.extend_from_slice(suffix.as_bytes());
        std::fs::write(&fixture, &line).unwrap();
        let script = r#"cat "$FIXTURE" || exit 1
printf '{"ask":"What next?"}' > .cm/result.json"#;
        let out = run(
            (&api.url, &tokens),
            &work,
            "lane-a",
            &[],
            script,
            &[("FIXTURE", fixture.to_str().unwrap())],
            None,
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let printed = out
            .stdout
            .split_inclusive(|b| *b == b'\n')
            .find(|part| part.starts_with(prefix.as_bytes()));
        assert!(
            printed == Some(line.as_slice()),
            "the {size}-byte line changed"
        );
        let sent = results(&api);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].path.ends_with("/asks"));
        let body = sent[0].json();
        assert_eq!(
            body["usage"]["input_tokens"].as_u64(),
            expected,
            "{size} bytes"
        );
        if expected.is_none() {
            assert!(body.get("usage").is_none());
        }
    }
}

/// A work card's ask and usage are filed even when a signal ends the command.
#[test]
fn an_ask_is_filed_after_a_signal() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = r#"echo '{"usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":2}}'
printf '{"ask":"which database?"}' > .cm/result.json
kill -KILL "$$""#;
    let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/asks");
    assert_eq!(sent[0].json()["reason"], "which database?");
    assert_eq!(sent[0].json()["usage"]["output_tokens"], 2);
}

#[test]
fn a_failed_command_names_the_agent_that_held_the_card() {
    for (kind, lane, agent) in [
        ("work", "build", "builder"),
        ("work", "study", "researcher"),
        ("work", "eval", "researcher"),
        ("preflight", "screen", "reader"),
        ("review", "audit", "reader"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), lane, FILES);
        let api = api(reply(kind, "claim-1", &base, FAR), |_, _| None);
        let out = run((&api.url, &tokens), &work, lane, &[], "exit 1", &[], None);
        assert!(out.status.success(), "{lane}: {:?}", text(&out));
        let sent = results(&api);
        let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
        assert!(
            reason.contains(&format!(
                "the {agent}'s command failed: exit status: 1, and the {agent} left no result"
            )),
            "{lane}: {reason}"
        );
    }
}

/// A missing or invalid result gives the claim back with the command's exit and the result's
/// problem. An earlier attempt's result has already been cleared.
#[test]
fn no_usable_result_gives_the_claim_back_with_the_exit_and_result_problem() {
    let mut wrong_reasons = Vec::new();
    for (row, script, ended, said) in [
        (
            "no result after success",
            "true",
            "exit status: 0",
            "left no result",
        ),
        (
            "no result after failure",
            "test ! -e .cm/result.json || exit 7; exit 1",
            "exit status: 1",
            "left no result",
        ),
        (
            "a key the schema lacks",
            r#"printf '{"summary":"s","extra":1}' > .cm/result.json"#,
            "exit status: 0",
            "does not match a work card's result",
        ),
        (
            "another kind's result after failure",
            r#"printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json; exit 1"#,
            "exit status: 1",
            "does not match a work card's result",
        ),
        (
            "both of the pair",
            r#"printf '{"summary":"s","ask":"q"}' > .cm/result.json"#,
            "exit status: 0",
            "sets both of summary and ask, or neither",
        ),
        (
            "adoption with an ask",
            r#"printf '{"ask":"q","adopt":["rule/r=rule.md"]}' > .cm/result.json"#,
            "exit status: 0",
            "sets adopt with an ask",
        ),
        (
            "adoption of the wrong JSON type",
            r#"printf '{"summary":"s","adopt":[42]}' > .cm/result.json"#,
            "exit status: 0",
            "does not match a work card's result",
        ),
        (
            "an interrupted write",
            r#"printf '{"summary":' > .cm/result.json; kill -KILL "$$""#,
            "signal: 9",
            "does not match a work card's result",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        std::fs::write(work.join(".git/info/exclude"), "/.cm/\n").unwrap();
        std::fs::create_dir(work.join(".cm")).unwrap();
        std::fs::write(
            work.join(".cm/result.json"),
            r#"{"summary":"An earlier attempt"}"#,
        )
        .unwrap();
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let made = format!("mkdir -p target/debug; {script}");
        let out = run((&api.url, &tokens), &work, "lane-a", &[], &made, &[], None);
        assert!(out.status.success(), "{row}: {:?}", text(&out));
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{row}");
        assert_eq!(
            sent[0].path, "/v1/epochs/demo/claims/claim-1/release",
            "{row}"
        );
        let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
        if !reason.contains(ended) || !reason.contains(said) {
            wrong_reasons.push(format!(
                "{row}: expected {ended:?} and {said:?}, got {reason:?}"
            ));
        }
        assert!(sent[0].json().get("usage").is_none(), "{row}");
        assert!(work.join("target/debug").is_dir(), "{row}");
    }
    assert!(wrong_reasons.is_empty(), "{}", wrong_reasons.join("\n"));
}

/// Only this worker can trigger the debug cutoff. At report time the API checks
/// that every holder of the group's lock is dead, then removes the marker.
/// The lock is released on exit even if an orphan is still waiting to be reaped.
#[cfg(debug_assertions)]
fn run_to_cutoff(
    work: &Path,
    tokens: &Path,
    base: &str,
    worker: &str,
    bin: Option<&Path>,
) -> (Request, String) {
    let signals = tempfile::tempdir().unwrap();
    let cutoff = signals.path().join("cutoff");
    let group = work.join(".cm/group");
    let trigger = cutoff.clone();
    let (send, seen) = std::sync::mpsc::channel();
    let api = api(reply("work", "claim-1", base, FAR), move |req, _| {
        if req.path.ends_with("/release") || req.path.ends_with("/result") {
            let gone = std::fs::File::open(&group)
                .and_then(|file| file.try_lock().map_err(std::io::Error::from));
            send.send((gone, std::fs::remove_file(&trigger))).unwrap();
        }
        None
    });
    let script = format!(
        r#"
    open my $group, ">", ".cm/group" or die $!;
    flock $group, LOCK_EX or die $!;
    my $cutoff = $ENV{{CM_TEST_LEASE_CUTOFF}};
    {worker}
"#
    );
    let mut command = cm_work(&[], (&api.url, tokens), work, "lane-a", &[]);
    if let Some(bin) = bin {
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        command.env("PATH", path);
    }
    let out = command
        .env("CM_TEST_LEASE_CUTOFF", cutoff)
        .env("CM_TEST_GRACE_MS", "200")
        .args(["perl", "-MPOSIX", "-MFcntl=:flock", "-e", &script])
        .output()
        .unwrap();
    let stderr = text(&out).1;
    signals.close().unwrap();
    assert!(out.status.success(), "{stderr}");
    let [sent]: [Request; 1] = results(&api).try_into().unwrap();
    let (gone, released) = seen.try_recv().unwrap();
    released.unwrap();
    gone.expect("the worker or its child survived the cutoff");
    (sent, stderr)
}

/// The cutoff kills the entire group, and what left it, before the release reaches the API.
#[cfg(debug_assertions)]
#[test]
fn a_command_that_outlives_its_lease_is_killed_with_all_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    // All three ignore TERM and hold the lock. Only the grandchild leaves the group.
    let worker = r#"
    $SIG{TERM} = "IGNORE";
    my $worker = $$;
    if (fork // die $!) { wait; exit }
    my $child = $$;
    if (fork // die $!) { wait; exit }
    POSIX::setsid() == $$ or die $!;
    kill(0, $worker, $child, $$) == 3 or die $!;
    open my $ready, ">", $cutoff or die $!;
    sleep 60;
"#;
    let (sent, stderr) = run_to_cutoff(&work, &tokens, &base, worker, None);
    assert_eq!(attempts(&tokens.join("state"))[0]["outcome"], "cutoff");
    assert!(
        stderr.contains(": ended 2 processes the agent left running: "),
        "{stderr}"
    );
    assert!(sent.path.ends_with("/release"));
    let body = sent.json();
    let reason = body["reason"].as_str().unwrap();
    assert!(reason.contains("ten minutes"), "{reason}");
    assert!(reason.contains("left no result"), "{reason}");
    assert!(
        reason.ends_with(&format!("(cutoff at Unix timestamp {})", FAR - 600)),
        "{reason}"
    );
}

/// The cutoff kills a worker still running after it wrote a valid result. Its work is submitted
/// in the time left on the lease.
#[cfg(debug_assertions)]
#[test]
fn a_summary_written_before_the_lease_cutoff_is_submitted() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let bin = forge(dir.path(), OPENS_ONE);
    let worker = r#"
    open my $src, ">", "src.txt" or die $!;
    print $src "done\n";
    close $src or die $!;
    open my $result, ">", ".cm/result.json" or die $!;
    print $result q|{"summary":"Finish the work"}|;
    close $result or die $!;

    open my $ready, ">", $cutoff or die $!;
    sleep while 1;
"#;
    let (sent, _) = run_to_cutoff(&work, &tokens, &base, worker, Some(&bin));
    assert_eq!(sent.path, "/v1/epochs/demo/claims/claim-1/result");
    let body = sent.json();
    assert_eq!(body["kind"], "submission");
    let head = body["revision"]["head"].as_str().unwrap();
    assert_eq!(
        sh(&work, &["log", "-1", "--format=%B", head]),
        "Finish the work"
    );
}

#[test]
fn a_blocked_reader_spends_neither_an_attempt_nor_a_round() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    for kind in ["review", "preflight", "ship"] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), kind, FILES);
        let claim = reply(kind, "claim-1", &base, FAR);
        // One attempt left. Only an ordinary release charges it.
        let attempts = Arc::new(AtomicUsize::new(2));
        let rounds = Arc::new(AtomicUsize::new(1));
        let api = {
            let attempts = attempts.clone();
            let rounds = rounds.clone();
            StandIn::start(move |req, _| match req.path.rsplit('/').next() {
                Some("runs") => (200, json!({"id":req.json()["id"]}).to_string()),
                Some("claims") if attempts.load(Relaxed) >= 3 => (
                    200,
                    json!({"kind":"capped","repeated":false,"bugs":[]}).to_string(),
                ),
                Some("claims") => (200, claim.to_string()),
                Some("result") => {
                    rounds.fetch_add(1, Relaxed);
                    (200, receipt("judged"))
                }
                Some("release") => {
                    if req.json()["setup"] != true {
                        attempts.fetch_add(1, Relaxed);
                    }
                    (200, receipt("released"))
                }
                _ => panic!("unexpected request: {}", req.path),
            })
        };
        let script = r#"printf '{"verdict":"fix","findings":[{"row":"checks","text":"unavailable"}],"blocked":"the tool host timed out"}' > .cm/result.json"#;
        let out = run((&api.url, &tokens), &work, kind, &[], script, &[], None);
        assert!(out.status.success(), "{kind}: {:?}", text(&out));
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{kind}");
        assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/release");
        assert_eq!(
            sent[0].json(),
            json!({"setup":true,"reason": "the reader could not check the subject: the tool host timed out"}),
            "{kind}"
        );
        assert_eq!(attempts.load(Relaxed), 2, "{kind}");
        assert_eq!(rounds.load(Relaxed), 1, "{kind}");

        let retry = cm(
            &api.url,
            &tokens,
            &[
                "--epoch", "demo", "claim", "--lane", kind, "--launch", "launch-2", "--card",
                "card-1",
            ],
        );
        assert!(retry.status.success(), "{kind}: {:?}", text(&retry));
        assert!(
            !text(&retry).0.contains("attempt cap"),
            "{:?}",
            text(&retry)
        );
    }
}

#[test]
fn a_blocked_accept_survives_a_failed_command_and_resend() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "review", FILES);
    let down = api(reply("review", "claim-1", &base, FAR), |_, _| {
        Some((503, problem("store", "down")))
    });
    let script = r#"echo '{"usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":2}}'
printf '{"verdict":"accept","findings":[],"blocked":"code would not open"}' > .cm/result.json
exit 1"#;
    let out = run(
        (&down.url, &tokens),
        &work,
        "review",
        &[],
        script,
        &[("CM_PATIENCE_SECONDS", "0")],
        None,
    );
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    let up = StandIn::start(|_, _| (200, receipt("released")));
    let out = resend(&up.url, &tokens, &work);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = up.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/release");
    assert_eq!(
        sent[0].json()["reason"],
        "the reader could not check the subject: code would not open"
    );
    assert_eq!(sent[0].json()["usage"]["output_tokens"], 2);
    assert_eq!(sent[0].json()["setup"], true);
    for attempt in results(&down) {
        assert_eq!(attempt.path, sent[0].path);
        assert_eq!(attempt.json(), sent[0].json());
    }
}

#[test]
fn a_gate_result_requires_blocked_as_text_or_null() {
    for result in [
        r#"{"verdict":"accept","findings":[]}"#,
        r#"{"verdict":"accept","findings":[],"blocked":false}"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "review", FILES);
        let api = api(reply("review", "claim-1", &base, FAR), |_, _| None);
        let script = format!("printf '%s' '{result}' > .cm/result.json");
        let out = run(
            (&api.url, &tokens),
            &work,
            "review",
            &[],
            &script,
            &[],
            None,
        );
        assert!(out.status.success(), "{result}: {:?}", text(&out));
        let sent = results(&api);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].path.ends_with("/release"), "{result}");
        let body = sent[0].json();
        let reason = body["reason"].as_str().unwrap();
        assert!(
            reason.contains("does not match a review card's result"),
            "{reason}"
        );
    }
}

/// A gate card's `fix` verdict and findings are posted after exit 1.
#[test]
fn a_fix_verdict_is_posted_after_exit_one() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, judged) = scene(dir.path(), "review", FILES);
    let api = api(reply("review", "claim-1", &judged, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (200, receipt("judged")))
    });
    let script = r#"echo '{"type":"item.completed","item":{"type":"command_execution","status":"failed","exit_code":1}}'
printf '{"verdict":"fix","findings":[{"row":"r1","text":"the test = missing"}],"blocked":null}' > .cm/result.json
exit 1"#;
    let bin = dir.path().join("bin");
    log_grant_reads(dir.path(), &bin);
    let out = run(
        (&api.url, &tokens),
        &work,
        "review",
        &["--direct"],
        script,
        &[],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(!dir.path().join("grant-read").exists());
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/result");
    let body = sent[0].json();
    assert!(body.get("blocked").is_none());
    assert_eq!(
        (body["kind"].as_str(), body["verdict"].as_str()),
        (Some("verdict"), Some("fix"))
    );
    assert_eq!(
        body["findings"],
        json!([{"row": "r1", "text": "the test = missing"}])
    );
}

/// A bug card's result is posted at the commit main holds, and `none` sends no remedy.
#[test]
fn a_bug_cards_result_is_posted() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "triage", FILES);
    let api = api(reply("bug", "claim-1", &base, FAR), |_, _| None);
    let bin = dir.path().join("bin");
    log_grant_reads(dir.path(), &bin);
    let out = run(
        (&api.url, &tokens),
        &work,
        "triage",
        &["--direct"],
        r#"printf '{"result":"none"}' > .cm/result.json"#,
        &[],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(!dir.path().join("grant-read").exists());
    let body = results(&api)[0].json();
    assert_eq!(body["kind"], "result");
    assert_eq!(body["revision"]["commit"], base.as_str());
    assert!(body.get("result").is_none(), "{body}");
}

#[test]
fn a_replace_without_a_front_child_gives_the_claim_back() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "triage", FILES);
    token(&tokens, "demo", "read", None);
    let api = api(reply("bug", "claim-1", &base, FAR), |req, _| {
        no_history(req)
    });
    let script = r#"printf '{"result":"replace","reason":"split"}' > .cm/result.json"#;
    let out = run((&api.url, &tokens), &work, "triage", &[], script, &[], None);
    assert!(!out.status.success(), "{:?}", text(&out));
    let writes = api.writes();
    assert_eq!(writes.len(), 3);
    assert_eq!(writes[1].path, "/v1/epochs/demo/runs");
    assert_eq!(writes[1].json()["stage"], "triage");
    assert_eq!(writes[2].path, "/v1/epochs/demo/claims/claim-1/release");
    let release = writes[2].json();
    assert_ne!(release["setup"], true);
    let reason = release["reason"].as_str().unwrap();
    assert!(reason.contains("cm child --front"), "{reason}");
    assert!(text(&out).1.contains(reason), "{:?}", text(&out));
}

#[test]
fn a_bug_cards_resume_is_posted_after_exit_one() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "triage", FILES);
    let api = api(reply("bug", "claim-1", &base, FAR), |_, _| None);
    let script = r#"printf '{"result":"resume","reason":"the runner\\nwas down"}' > .cm/result.json; exit 1"#;
    let out = run((&api.url, &tokens), &work, "triage", &[], script, &[], None);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/result");
    let body = sent[0].json();
    assert_eq!(body["kind"], "result");
    assert_eq!(body["revision"]["commit"], base.as_str());
    assert_eq!(body["result"], "resume");
    assert_eq!(body["reason"], "the runner was down");
}

/// The API refuses a remedy without its reason, so the claim goes back with what is missing.
#[test]
fn a_remedy_without_a_reason_gives_the_claim_back() {
    for result in [
        r#"{"result":"replace","ask":null}"#,
        r#"{"result":"resume","reason":" ","ask":null}"#,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "triage", FILES);
        let api = api(reply("bug", "claim-1", &base, FAR), |_, _| None);
        let script = format!("printf '%s' '{result}' > .cm/result.json");
        let out = run(
            (&api.url, &tokens),
            &work,
            "triage",
            &[],
            &script,
            &[],
            None,
        );
        assert!(out.status.success(), "{:?}", text(&out));
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{result}");
        assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/release");
        let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
        assert!(reason.contains("and no reason: say why"), "{reason}");
    }
}

/// A card that adopts a pull request is worked on its branch, and that pull request is the one
/// submitted; no other is opened.
#[test]
fn an_adopted_branch_is_worked_and_submitted() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    sh(&work, &["checkout", "-q", "-b", "card/demo/card-1"]);
    std::fs::write(work.join("src.txt"), "a person's start\n").unwrap();
    sh(&work, &["commit", "-q", "-am", "a person's start"]);
    sh(&work, &["push", "-q", "origin", "card/demo/card-1"]);
    sh(&work, &["checkout", "-q", "--detach", "main"]);
    sh(&work, &["branch", "-q", "-D", "card/demo/card-1"]);
    let mut claimed = reply("work", "claim-1", &base, FAR);
    claimed["target"]["pull"] = json!(7);
    let api = api(claimed, |_, _| None);
    let url = "https://forge.example.invalid/o/r/pull/7";
    let bin = forge(
        dir.path(),
        r#"[ "$call $number" = "read 7" ] || exit 1
branch=card/demo/card-1 title='"More"' body='"More"'
pull 7 "$(git rev-parse HEAD)" OPEN"#,
    );
    let script = r#"echo more >> src.txt; printf '{"summary":"More"}' > .cm/result.json"#;
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        script,
        &[],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let body = results(&api)[0].json();
    assert_eq!(body["revision"]["pull"], url);
    assert_eq!(
        sh(&work, &["show", "card/demo/card-1:src.txt"]),
        "a person's start\nmore"
    );
    let log = std::fs::read_to_string(dir.path().join("gh.log")).unwrap();
    assert!(!log.contains("POST") && !log.contains("PATCH"), "{log}");
}

/// A gate card whose worktree the command moved off the judged commit posts no verdict: the
/// claim is given back with what stopped it, and `cm work` fails.
#[test]
fn a_gate_whose_worktree_moved_gives_the_claim_back() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, _) = scene(dir.path(), "review", FILES);
    let judged = commit(&work, &[("src.txt", "b\n")], "the change under review");
    let api = api(reply("review", "claim-1", &judged, FAR), |_, _| None);
    let script = &format!("git checkout -q --detach HEAD~1; {ACCEPT}");
    let out = run((&api.url, &tokens), &work, "review", &[], script, &[], None);
    assert!(!out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/release"));
    let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
    assert!(
        reason.contains(&format!("from the judged {judged}")),
        "{reason}"
    );
}

/// A worker killed before it committed leaves its changes on the card's branch; the next
/// claim's setup commits them as an attempt cut short, and they go with the next submission.
#[test]
fn a_worktree_left_dirty_by_a_killed_worker_is_carried_on_its_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let first = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let out = run(
        (&first.url, &tokens),
        &work,
        "lane-a",
        &[],
        "echo half > src.txt; kill -9 $$",
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(results(&first)[0].path.ends_with("/release"));
    let next = api(reply("work", "claim-2", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), OPENS_ONE);
    let script = r#"echo done > other.txt; printf '{"summary":"Finish"}' > .cm/result.json"#;
    let out = run(
        (&next.url, &tokens),
        &work,
        "lane-a",
        &[],
        script,
        &[],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let head = results(&next)[0].json()["revision"]["head"]
        .as_str()
        .unwrap()
        .to_owned();
    let subjects = sh(&work, &["log", "--format=%s", &format!("{base}..{head}")]);
    assert_eq!(
        subjects,
        "Finish\nAn earlier attempt was cut short; its changes, kept"
    );
    assert_eq!(sh(&work, &["show", &format!("{head}:src.txt")]), "half");
}

#[test]
fn reusing_a_checkout_preserves_an_interrupted_conflict_resolution() {
    interrupted_conflict(Conflict::Merge, Resolution::Unstaged);
}

#[test]
fn a_hand_claim_keeps_a_staged_conflict_resolution() {
    interrupted_conflict(Conflict::Merge, Resolution::Staged);
}

#[test]
fn a_hand_claim_keeps_a_resolution_only_in_the_index() {
    interrupted_conflict(Conflict::Merge, Resolution::IndexOnly);
}

#[test]
fn a_hand_claim_keeps_the_file_staged_in_a_modify_delete_conflict() {
    interrupted_conflict(Conflict::Merge, Resolution::KeepModified);
}

#[test]
fn a_retry_keeps_a_submodule_staged_during_a_merge_even_when_git_ignores_it() {
    interrupted_conflict(Conflict::Merge, Resolution::Submodule);
}

#[test]
fn a_missing_merge_snapshot_leaves_the_resolution_in_place() {
    interrupted_conflict(Conflict::Merge, Resolution::NoSnapshot);
}

#[test]
fn work_keeps_unstaged_resolutions_during_a_rebase_am_pick_or_revert() {
    for conflict in PATCH_CONFLICTS {
        interrupted_conflict(conflict, Resolution::Unstaged);
    }
}

#[test]
fn a_hand_claim_keeps_staged_resolutions_during_a_rebase_am_pick_or_revert() {
    for conflict in PATCH_CONFLICTS {
        interrupted_conflict(conflict, Resolution::Staged);
    }
}

#[test]
fn a_missing_snapshot_during_am_or_rebase_leaves_the_resolution_in_place() {
    interrupted_conflict(Conflict::Am, Resolution::NoSnapshot);
    interrupted_conflict(Conflict::Rebase, Resolution::NoSnapshot);
}

enum Conflict {
    Merge,
    Rebase,
    Apply,
    Am,
    Pick,
    Revert,
}

const PATCH_CONFLICTS: [Conflict; 5] = [
    Conflict::Rebase,
    Conflict::Apply,
    Conflict::Am,
    Conflict::Pick,
    Conflict::Revert,
];

enum Resolution {
    Unstaged,
    Staged,
    IndexOnly,
    KeepModified,
    Submodule,
    NoSnapshot,
}

impl Conflict {
    fn operation(&self) -> (&'static str, &'static str) {
        match self {
            Self::Merge => ("merge", "MERGE_HEAD"),
            Self::Rebase => ("rebase", "rebase-merge/stopped-sha"),
            Self::Apply => ("rebase", "rebase-apply/rebasing"),
            Self::Am => ("am", "rebase-apply/applying"),
            Self::Pick => ("cherry-pick", "CHERRY_PICK_HEAD"),
            Self::Revert => ("revert", "REVERT_HEAD"),
        }
    }

    fn start(&self) -> &'static str {
        match self {
            Self::Merge => "git merge side",
            Self::Rebase => "git rebase side",
            Self::Apply => "git rebase --apply side",
            Self::Am => "git format-patch -1 --stdout side | git am --3way",
            Self::Pick => "git cherry-pick side",
            Self::Revert => "git revert side",
        }
    }
}

fn interrupted_conflict(conflict: Conflict, resolution: Resolution) {
    let start = conflict.start();
    let (command, before_kill) = match resolution {
        Resolution::Unstaged => ("work", ""),
        Resolution::Staged | Resolution::KeepModified => ("claim", "git add src.txt"),
        Resolution::IndexOnly => (
            "claim",
            "git add src.txt\ngit restore --source=AUTO_MERGE --worktree src.txt",
        ),
        Resolution::Submodule => (
            "work",
            r#"git config diff.ignoreSubmodules all
git update-index --add --cacheinfo "160000,$(git rev-parse side),sub""#,
        ),
        Resolution::NoSnapshot => ("work", "git update-ref -d AUTO_MERGE"),
    };
    let (ours, resolve) = match resolution {
        // Keep the surviving file exactly as Git wrote it, with a second conflict still open.
        Resolution::KeepModified => (
            "git rm -q src.txt\necho '# ours' >> .gitignore",
            "test -n \"$(git ls-files -u -- .gitignore)\"",
        ),
        Resolution::Submodule => ("echo ours > src.txt", ""),
        _ => (
            "echo ours > src.txt",
            "grep -q '^<<<<<<<' src.txt\necho resolved > src.txt",
        ),
    };
    let script = format!(
        r#"git checkout -qb side
echo theirs > src.txt
echo '# theirs' >> .gitignore
git commit -qam theirs
git checkout -q card/demo/card-1
{ours}
git commit -qam ours
{start} && exit 1
test -n "$(git ls-files -u -- src.txt)"
{resolve}
{before_kill}
"#
    );
    let why = match resolution {
        Resolution::NoSnapshot => "cannot compare with AUTO_MERGE",
        Resolution::KeepModified => "the index records a conflict resolution",
        _ => "changes since AUTO_MERGE",
    };
    interrupted(conflict, &script, command, why, |work| {
        let contents = match resolution {
            Resolution::IndexOnly | Resolution::Submodule => {
                format!("{}\n", sh(work, &["show", "AUTO_MERGE:src.txt"]))
            }
            Resolution::KeepModified => "theirs\n".to_owned(),
            _ => "resolved\n".to_owned(),
        };
        assert_eq!(
            std::fs::read_to_string(work.join("src.txt")).unwrap(),
            contents,
            "{start}"
        );
        if matches!(resolution, Resolution::KeepModified) {
            assert_eq!(sh(work, &["show", ":src.txt"]), "theirs");
            assert_eq!(sh(work, &["show", "AUTO_MERGE:src.txt"]), "theirs");
        } else if command == "claim" {
            assert_eq!(sh(work, &["show", ":src.txt"]), "resolved");
        }
    });
}

#[test]
fn a_second_conflict_keeps_the_resolution_already_continued() {
    for conflict in PATCH_CONFLICTS {
        let start = match conflict {
            Conflict::Pick => "git cherry-pick side~ side",
            Conflict::Revert => "git revert side~ side",
            Conflict::Am => "git format-patch -2 --stdout side | git am --3way",
            _ => conflict.start(),
        };
        continued(conflict, start);
    }
    continued(Conflict::Am, "git format-patch -2 --stdout side | git am");
}

fn continued(conflict: Conflict, start: &str) {
    let (operation, _) = conflict.operation();
    let script = format!(
        r#"echo base > second
git add second
git commit -qm base
git checkout -qb side
echo theirs > src.txt
git commit -qam first
echo another-theirs > second
git commit -qam second
git checkout -q card/demo/card-1
echo ours > src.txt
git commit -qam first
echo another-ours > second
git commit -qam second
{start} && exit 1
echo resolved > src.txt
git add src.txt
GIT_EDITOR=true git {operation} --continue && exit 1
"#
    );
    interrupted(conflict, &script, "work", "earlier steps", |work| {
        assert_eq!(sh(work, &["show", "HEAD:src.txt"]), "resolved", "{start}");
        assert_eq!(std::fs::read(work.join("src.txt")).unwrap(), b"resolved\n");
        if start.ends_with("git am") {
            assert_eq!(
                std::fs::read_to_string(work.join(".git/rebase-apply/next"))
                    .unwrap()
                    .trim(),
                "2"
            );
            assert_eq!(sh(work, &["status", "--porcelain"]), "");
        } else {
            assert!(
                !sh(work, &["ls-files", "-u", "--", "second"]).is_empty(),
                "{start}"
            );
        }
    });
}

#[test]
fn a_revert_keeps_edits_staged_before_the_conflict() {
    for file in ["new.txt", "src.txt"] {
        let script = format!(
            r#"git checkout -qb side
echo theirs > src.txt
git commit -qam theirs
git checkout -q card/demo/card-1
echo ours > src.txt
git commit -qam ours
echo staged > {file}
git add {file}
git revert -n side && exit 1
"#
        );
        interrupted(
            Conflict::Revert,
            &script,
            "work",
            "staged before the revert",
            |work| {
                let at = if file == "src.txt" {
                    ":2:src.txt"
                } else {
                    ":new.txt"
                };
                assert_eq!(sh(work, &["show", at]), "staged");
                assert!(
                    std::fs::read_to_string(work.join(file))
                        .unwrap()
                        .contains("staged")
                );
            },
        );
    }
}

#[test]
fn an_abort_keeps_recreated_files_even_when_ignored() {
    for conflict in PATCH_CONFLICTS {
        recreated(conflict, true);
    }
    recreated(Conflict::Am, false);
}

fn recreated(conflict: Conflict, ignored: bool) {
    // Reverting an addition removes the file just as picking a deletion does.
    let (base, side, ours) = if matches!(conflict, Conflict::Revert) {
        (
            "echo settings >> .git/info/exclude",
            "echo base > settings; git add -f settings",
            "echo base > settings; git add -f settings",
        )
    } else {
        (
            "echo base > settings; git add settings; git commit -qm base",
            "git rm -q settings",
            "",
        )
    };
    let ignore = if ignored && !matches!(conflict, Conflict::Revert) {
        "echo settings >> .gitignore"
    } else {
        ""
    };
    let start = conflict.start();
    let script = format!(
        r#"{base}
git checkout -qb side
{side}
{ignore}
echo theirs > src.txt
git commit -qam theirs
git checkout -q card/demo/card-1
{ours}
echo ours > src.txt
git commit -qam ours
{start} && exit 1
test ! -e settings
test -n "$(git ls-files -u -- src.txt)"
echo recreated > settings
"#
    );
    interrupted(conflict, &script, "work", "settings", |work| {
        assert_eq!(
            std::fs::read(work.join("settings")).unwrap(),
            b"recreated\n",
            "{start}"
        );
        assert_eq!(sh(work, &["ls-files", "settings"]), "");
        assert_eq!(
            !sh(work, &["ls-files", "-oi", "--exclude-standard", "settings"]).is_empty(),
            ignored
        );
    });
}

fn interrupted(conflict: Conflict, script: &str, command: &str, why: &str, check: impl Fn(&Path)) {
    let (operation, marker) = conflict.operation();
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let bin = forge(dir.path(), OPENS_ONE);
    let first = reply("work", "claim-1", &base, FAR);
    let mut second = reply("work", "claim-2", &base, FAR);
    second["generation"] = json!(2);
    let api = api_with_claims(
        move |req| match req.json()["launch"].as_str() {
            Some("launch-1") => first.to_string(),
            Some("launch-2") => second.to_string(),
            other => panic!("unexpected launch {other:?}"),
        },
        |_, _| None,
    );
    let script = format!("set -eu\n{script}\nkill -KILL \"$$\"");
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        &script,
        &[],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/claims/claim-1/release"));
    assert_ne!(sent[0].json()["setup"], true);
    let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("signal: 9"), "{reason}");
    check(&work);
    let head = sh(&work, &["rev-parse", "HEAD"]);
    let claim = || std::fs::read(work.join(".cm/claim.json")).unwrap();
    let previous = claim();
    let mark = || match conflict {
        Conflict::Merge | Conflict::Pick | Conflict::Revert => sh(&work, &["rev-parse", marker]),
        _ => std::fs::read_to_string(work.join(".git").join(marker)).unwrap(),
    };
    let original_mark = mark();
    if matches!(
        conflict,
        Conflict::Merge | Conflict::Pick | Conflict::Revert
    ) {
        assert_eq!(original_mark, sh(&work, &["rev-parse", "side"]));
    }
    let index = || sh(&work, &["ls-files", "--stage"]);
    let staged = index();
    let mut args = vec![
        "--epoch",
        "demo",
        command,
        "--lane",
        "lane-a",
        "--launch",
        "launch-2",
        "--card",
        "card-1",
        "--worktree",
        work.to_str().unwrap(),
    ];
    if command == "work" {
        args.extend(["--", "sh", "-c", "touch .cm/started"]);
    }
    let out = cm_with_path(&api.url, &tokens, &bin, &args);
    check(&work);
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), head, "{script}");
    assert_eq!(index(), staged, "{script}");
    assert_eq!(mark(), original_mark, "{script}");
    assert_eq!(claim(), previous);
    assert!(!work.join(".cm/started").exists());
    assert!(!out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 2);
    assert!(sent[1].path.ends_with("/claims/claim-2/release"));
    let release = sent[1].json();
    assert_eq!(release["setup"], true);
    for message in [text(&out).1.as_str(), release["reason"].as_str().unwrap()] {
        assert!(message.contains(why), "{message}");
        assert!(message.contains(work.to_str().unwrap()), "{message}");
        assert!(
            message.contains(&format!("Finish or put aside the {operation}")),
            "{message}"
        );
    }
}

/// A claim that names card-1 when only another card is claimable is answered nothing
/// claimable: `cm work` exits 0, runs nothing and deletes nothing.
#[test]
fn a_card_named_when_another_is_claimable_claims_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, _) = scene(dir.path(), "lane-a", FILES);
    let api = StandIn::start(|_, _| (409, problem("nothing_claimable", "nothing for card-1")));
    std::fs::create_dir_all(work.join("target/debug")).unwrap();
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        "touch ran",
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        text(&out).0,
        "nothing claimable for card-1 or its descendants on lane-a\n"
    );
    assert!(!work.join("ran").exists(), "the command ran");
    assert!(work.join("target/debug").exists(), "target was deleted");
    let seen = api.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].json()["card"], "card-1");
    assert_eq!(seen[0].json()["launch"], "launch-1");
}

/// In a linked worktree, where `.git` is a file, a gate's scratch reset cleans what was left
/// and `.cm/` survives it: the command finds the claim laid out.
#[test]
fn a_linked_worktree_keeps_its_cm_through_the_reset() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, judged) = scene(dir.path(), "review", FILES);
    let linked = dir.path().join("linked");
    sh(
        &work,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    assert!(linked.join(".git").is_file());
    std::fs::write(linked.join("left.txt"), "left by someone\n").unwrap();
    let api = api(reply("review", "claim-1", &judged, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (200, receipt("judged")))
    });
    let script = &format!("test -f .cm/claim.json && test -f .cm/packet.md || exit 9\n{ACCEPT}");
    let out = run(
        (&api.url, &tokens),
        &linked,
        "review",
        &[],
        script,
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(!linked.join("left.txt").exists());
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/result");
    assert_eq!(sent[0].json()["verdict"], "accept");
    assert!(sent[0].json().get("blocked").is_none());
    assert!(linked.join(".cm/claim.json").exists());
}

/// A report answered 503 is sent again, the same body, and the answer that follows is the
/// answer: nothing is kept.
#[test]
fn a_report_answered_503_is_sent_again_until_it_is_answered() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let api = api(reply("work", "claim-1", &base, FAR), move |req, _| {
        let first = req.path.ends_with("/asks")
            && asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        first.then(|| (503, problem("store", "busy")))
    });
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        r#"printf '{"ask":"a question"}' > .cm/result.json"#,
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let asks = results(&api);
    assert_eq!(asks.len(), 2);
    assert_eq!(asks[0].body, asks[1].body);
    assert!(!work.join(".cm/unsent.json").exists());
}

const WORK_USAGE: &str = "Usage: cm work [OPTIONS] --lane <LANE> [-- <COMMAND>...]
       cm work --resend --worktree <WORKTREE>";

#[test]
fn work_help_shows_how_to_resend_without_a_lane() {
    let out = cm_command().args(["work", "--help"]).output().unwrap();
    assert!(out.status.success());
    let help = text(&out).0;
    assert!(help.contains(WORK_USAGE), "{help}");
    assert!(help.contains("cm work --resend --worktree ."), "{help}");
}

/// A report that never gets an answer is kept whole in `.cm/unsent.json`, `.cm/result.json`
/// stays, and the last line starts `unsent:`; `--resend` sends the same body once the API
/// answers, prints the receipt and removes the file.
#[test]
fn a_report_that_never_gets_an_answer_is_kept_and_resent() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "review", FILES);
    let down = api(reply("review", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (503, problem("store", "down")))
    });
    let out = run(
        (&down.url, &tokens),
        &work,
        "review",
        &[],
        ACCEPT,
        &[("CM_PATIENCE_SECONDS", "2")],
        None,
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    assert!(work.join(".cm/unsent.json").exists());
    assert!(work.join(".cm/result.json").exists());
    let before = attempts(&tokens.join("state"));
    assert_eq!(before.len(), 1);
    let lost = results(&down).last().unwrap().json();
    assert!(results(&down).len() >= 2, "sent again before it was kept");
    let up = StandIn::start(|_, _| (200, receipt("judged")));
    let out = cm(
        &up.url,
        &tokens,
        &[
            "work",
            "--lane",
            "review",
            "--resend",
            "--worktree",
            work.to_str().unwrap(),
        ],
    );
    assert_eq!(out.status.code(), Some(2));
    let stderr = text(&out).1;
    assert!(
        stderr.contains("'--resend' cannot be used with:\n  --lane <LANE>"),
        "{stderr}"
    );
    assert!(stderr.contains(WORK_USAGE), "{stderr}");
    assert!(up.requests().is_empty());
    assert!(work.join(".cm/unsent.json").exists());

    let out = resend(&up.url, &tokens, &work);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("judged"), "{:?}", text(&out));
    let seen = up.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/epochs/demo/claims/claim-1/result");
    assert_eq!(seen[0].json(), lost);
    assert_eq!(records(&tokens).len(), 1, "resend starts no harness");
    assert_eq!(attempts(&tokens.join("state")), before);
    assert!(!work.join(".cm/unsent.json").exists());
}

/// A pull-request card whose report was kept unsent after its push, and the kept file's text.
fn kept_after_a_push(dir: &Path) -> (PathBuf, PathBuf, String) {
    let (work, tokens, base) = scene(dir, "lane-a", FILES);
    let down = api(reply("work", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (503, problem("store", "down")))
    });
    let bin = forge(dir, OPENS_ONE);
    let out = run(
        (&down.url, &tokens),
        &work,
        "lane-a",
        &[],
        r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#,
        &[("CM_PATIENCE_SECONDS", "0")],
        Some(&bin),
    );
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    let kept = std::fs::read_to_string(work.join(".cm/unsent.json")).unwrap();
    (work, tokens, kept)
}

/// `--resend` against each answer: a receipt or a refusal (`claim_closed`, a holder refusal, a
/// closed epoch) removes the file and prints it, a refusal with the card and what was pushed;
/// no answer, and a token refusal a renewed token may change, keep it.
#[test]
fn a_resend_removes_the_file_on_every_final_answer_and_keeps_it_otherwise() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, kept) = kept_after_a_push(dir.path());
    let head = serde_json::from_str::<Value>(&kept).unwrap()["report"]["body"]["revision"]["head"]
        .as_str()
        .unwrap()
        .to_owned();
    let closed =
        json!({"code": "claim_closed", "sentence": "the claim is closed", "card": "card-1"});
    for (row, status, answer, removed) in [
        ("submitted", 200, receipt("submitted"), true),
        ("claim_closed", 409, closed.to_string(), true),
        (
            "not_holder",
            403,
            problem("not_holder", "not this claim's holder"),
            true,
        ),
        (
            "epoch_closed",
            409,
            problem("epoch_closed", "demo is closed"),
            true,
        ),
        ("store", 503, problem("store", "down"), false),
        (
            "wrong_scope",
            403,
            problem("wrong_scope", "remint the worker grant"),
            false,
        ),
        (
            "token_expired",
            401,
            problem("token_expired", "the token has expired"),
            false,
        ),
    ] {
        std::fs::write(work.join(".cm/unsent.json"), &kept).unwrap();
        let api = StandIn::start(move |_, _| (status, answer.clone()));
        let out = resend(&api.url, &tokens, &work);
        assert_eq!(
            !work.join(".cm/unsent.json").exists(),
            removed,
            "{row}: {:?}",
            text(&out)
        );
        assert_eq!(
            out.status.success(),
            row == "submitted",
            "{row}: {:?}",
            text(&out)
        );
        let (stdout, stderr) = text(&out);
        match (row, removed) {
            ("submitted", _) => assert!(stdout.contains(row), "{row}: {stdout}"),
            (_, true) => {
                assert!(
                    stderr.contains(&format!("refused {row}")),
                    "{row}: {stderr}"
                );
                assert!(
                    stderr.contains(&format!(
                        "card card-1: {head} is pushed, with the pull request https://forge.example.invalid/o/r/pull/1"
                    )),
                    "{row}: {stderr}"
                );
            }
            (_, false) => {
                assert!(last_line(&out).starts_with("unsent: "), "{row}: {stderr}");
                assert!(stderr.contains(row), "{row}: {stderr}");
            }
        }
    }
}

/// An adopting direct submit whose reply was lost keeps the files it adopts: the resend is
/// answered `unregistered`, registers each under the claim, and sends the same body once more.
#[test]
fn an_adopting_submit_kept_unsent_registers_on_its_resend() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(
        dir.path(),
        "rules",
        &[
            DIRECT_GRANT,
            (".gitignore", "/target/\n"),
            ("rules/r.md", "a rule\n"),
        ],
    );
    let down = api(reply("work", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (503, problem("store", "down")))
    });
    let w = work.to_str().unwrap();
    let out = cm(
        &down.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "rules",
            "--launch",
            "launch-1",
            "--card",
            "card-1",
            "--worktree",
            w,
            "--direct",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::write(work.join("rules/r.md"), "a better rule\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &down.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("CM_PATIENCE_SECONDS", "0")
        .args(["submit", "--worktree", w, "--launch", "launch-1"])
        .args([
            "--summary",
            "Sharpen the rule",
            "--adopt",
            "rule/r=rules/r.md",
        ])
        .output()
        .unwrap();
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    let lost = results(&down).last().unwrap().json();
    assert_eq!(origin_main(&work), sh(&work, &["rev-parse", "HEAD"]));
    let store = std::sync::Mutex::new(Store::default());
    let up = StandIn::start(move |req, _| store.lock().unwrap().answer(req).unwrap());
    let out = resend(&up.url, &tokens, &work);
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = up.requests();
    let paths: Vec<&str> = seen.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/v1/epochs/demo/claims/claim-1/result",
            "/v1/revisions/rule/r?claim=claim-1",
            "/v1/epochs/demo/claims/claim-1/result"
        ]
    );
    assert_eq!(seen[2].json(), lost);
    assert_eq!(seen[1].json()["text"], "a better rule\n");
    assert!(!work.join(".cm/unsent.json").exists());
}

const ADOPTING_RESULT: &str =
    r#"{"summary":"Update recipes","ask":null,"adopt":["rule/r=rule.md","skill/s=skill.md"]}"#;

const MARK_AND_SUBMIT: &str = r#"touch .cm/harness-ran
echo changed > src.txt
printf '{"summary":"Change src"}' > .cm/result.json"#;

fn assert_grant_refusal(api: &StandIn, out: &Output, why: &str) -> String {
    let last = last_line(out);
    assert!(!out.status.success(), "{:?}", text(out));
    for expected in ["o/r", DIRECT_GRANT.0, why] {
        assert!(last.contains(expected), "{:?}", text(out));
    }
    let sent = results(api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/claims/claim-1/release"));
    let body = sent[0].json();
    let reason = body["reason"].as_str().unwrap();
    assert!(
        reason.ends_with(last.strip_prefix("cm: ").unwrap()),
        "{reason}"
    );
    reason.to_owned()
}

#[test]
fn a_direct_grant_has_to_come_from_fetched_main() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let first = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), "exit 99");
    std::fs::write(work.join(DIRECT_GRANT.0), DIRECT_GRANT.1).unwrap();
    let direct_work = |api: &StandIn| {
        run(
            (&api.url, &tokens),
            &work,
            "lane-a",
            &["--direct"],
            MARK_AND_SUBMIT,
            &[],
            Some(&bin),
        )
    };
    let out = direct_work(&first);
    let reason = assert_grant_refusal(&first, &out, "no file");
    assert!(reason.starts_with("the worktree could not be set up for the claim"));
    assert!(!work.join(".cm/harness-ran").exists());
    assert!(!work.join(".cm/claim.json").exists());
    assert_eq!(origin_main(&work), base);
    assert_eq!(sh(&work, &["branch", "--show-current"]), "main");
    assert_eq!(sh(&work, &["status", "--porcelain"]), "?? .cm-direct.toml");

    let granted = commit(&work, &[DIRECT_GRANT], "Allow direct commits");
    // The checked-out revision lacks the grant, but origin's newly fetched main has it.
    sh(&work, &["checkout", "-q", "--detach", &base]);
    let mut repeated = reply("work", "claim-2", &base, FAR);
    repeated["repeated"] = json!(true);
    let second = api(repeated, |_, _| None);
    let out = direct_work(&second);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(work.join(".cm/harness-ran").exists());
    let pushed = origin_main(&work);
    assert_eq!(sh(&work, &["rev-parse", &format!("{pushed}^")]), granted);
    assert_eq!(
        sh(&work, &["show", &format!("{pushed}:src.txt")]),
        "changed"
    );
    assert_eq!(results(&second)[0].json()["revision"]["commit"], pushed);
    assert!(!dir.path().join("gh.log").exists());
}

#[test]
fn an_invalid_direct_grant_gives_the_claim_back_before_checkout() {
    refuse_direct_grant(
        "repository = 'elsewhere/repo'\n",
        "names \"elsewhere/repo\"",
    );
}

#[test]
fn a_malformed_direct_grant_gives_the_claim_back_before_checkout() {
    refuse_direct_grant("repository = [\n", "cannot parse");
    refuse_direct_grant("repository = 'o/r'\nextra = true\n", "cannot parse");
}

#[test]
fn a_direct_grant_that_names_workflows_lets_a_worker_commit_to_main() {
    let dir = tempfile::tempdir().unwrap();
    let grant =
        "repository = 'o/r'\nworkflows = ['CI']\none_at_a_time = true\nby_hand = ['other']\n";
    let files = [FILES, &[(DIRECT_GRANT.0, grant)]].concat();
    let (work, tokens, base) = scene(dir.path(), "lane-a", &files);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), "exit 99");
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &["--direct"],
        MARK_AND_SUBMIT,
        &[],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let pushed = origin_main(&work);
    assert_eq!(sh(&work, &["rev-parse", &format!("{pushed}^")]), base);
    assert_eq!(results(&api)[0].json()["revision"]["commit"], pushed);
    assert!(!dir.path().join("gh.log").exists());
}

fn refuse_direct_grant(grant: &str, why: &str) {
    let dir = tempfile::tempdir().unwrap();
    let files = [FILES, &[(DIRECT_GRANT.0, grant)]].concat();
    let (work, tokens, base) = scene(dir.path(), "lane-a", &files);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), "exit 99");
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &["--direct"],
        MARK_AND_SUBMIT,
        &[],
        Some(&bin),
    );
    let reason = assert_grant_refusal(&api, &out, why);
    assert!(reason.starts_with("the worktree could not be set up for the claim"));
    assert!(!work.join(".cm/harness-ran").exists());
    assert!(!work.join(".cm/claim.json").exists());
    assert_eq!(origin_main(&work), base);
    assert_eq!(sh(&work, &["branch", "--show-current"]), "main");
    assert!(!dir.path().join("gh.log").exists());
}

#[test]
fn a_direct_grant_removed_or_reassigned_during_work_stops_the_push() {
    for (edit, why) in [
        (
            "echo \"by_hand = ['src.txt']\" >> ../other/.cm-direct.toml",
            "src.txt",
        ),
        ("git -C ../other rm -q .cm-direct.toml", "no file"),
        (
            "echo \"repository = 'elsewhere/repo'\" > ../other/.cm-direct.toml",
            "names \"elsewhere/repo\"",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
        sh(dir.path(), &["clone", "-q", "origin.git", "other"]);
        let other = dir.path().join("other");
        sh(&other, &["config", "user.email", "t@example.invalid"]);
        sh(&other, &["config", "user.name", "t"]);
        executable(
            &work.join(".git/hooks/pre-push"),
            "#!/bin/sh\ntouch ../push-attempted\n",
        );
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let bin = forge(dir.path(), "exit 99");
        let script = format!(
            "set -e\n{edit}\n git -C ../other commit -qam 'Revoke grant'\n\
             git -C ../other push -q origin HEAD:main\n{MARK_AND_SUBMIT}"
        );
        let out = run(
            (&api.url, &tokens),
            &work,
            "lane-a",
            &["--direct"],
            &script,
            &[],
            Some(&bin),
        );
        assert_grant_refusal(&api, &out, why);
        assert!(work.join(".cm/harness-ran").exists());
        assert!(!dir.path().join("push-attempted").exists());
        assert!(!dir.path().join("gh.log").exists());
        let revoked = sh(&other, &["rev-parse", "HEAD"]);
        assert_eq!(
            sh(&other, &["diff", "--name-only", &base, &revoked]),
            DIRECT_GRANT.0
        );
        assert_eq!(origin_main(&work), revoked);
    }
}

#[test]
fn a_direct_work_result_submits_both_adoptions() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = direct_scene(dir.path(), "rules");
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = format!(
        "printf 'A rule.\\nSecond line.\\n' > rule.md\n\
         printf 'A skill.\\nLast line.\\n' > skill.md\n\
         printf '%s' '{ADOPTING_RESULT}' > .cm/result.json"
    );
    let out = run(
        (&api.url, &tokens),
        &work,
        "rules",
        &["--direct"],
        &script,
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let pushed = origin_main(&work);
    assert_ne!(pushed, base);
    let sent = results(&api);
    assert_eq!(
        sent.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
        [
            "/v1/epochs/demo/claims/claim-1/result",
            "/v1/revisions/rule/r?claim=claim-1",
            "/v1/revisions/skill/s?claim=claim-1",
            "/v1/epochs/demo/claims/claim-1/result",
        ]
    );
    let submitted = sent[3].json();
    assert_eq!(sent[0].json(), submitted);
    assert_eq!(
        submitted["revision"],
        json!({"kind": "commit", "commit": pushed})
    );
    let files = &sent[1..3];
    for (i, (name, path, contents)) in [
        ("rule/r", "rule.md", "A rule.\nSecond line.\n"),
        ("skill/s", "skill.md", "A skill.\nLast line.\n"),
    ]
    .into_iter()
    .enumerate()
    {
        let file = files[i].json();
        assert_eq!(file["commit"], pushed);
        assert_eq!(file["path"], path);
        assert_eq!(file["text"], contents);
        assert_eq!(
            submitted["adopts"][i],
            json!({
                "reference": format!("cmrn::{name}@{pushed}"), "hash": file["hash"],
            })
        );
    }
    assert_eq!(submitted["adopts"].as_array().unwrap().len(), 2);
}

#[test]
fn a_work_result_checks_adoptions_before_commit() {
    let input = serde_json::from_str::<Value>(ADOPTING_RESULT).unwrap();
    let valid = input["adopt"][1].as_str().unwrap();
    for (direct, entry, message) in [
        (
            false,
            valid,
            "--adopt needs a repository that takes no pull requests",
        ),
        (
            false,
            "skill/s",
            "--adopt needs a repository that takes no pull requests",
        ),
        (true, "skill/s", "--adopt skill/s: <kind>/<id>=<path>"),
        (true, "skill/s=", "--adopt skill/s=: <kind>/<id>=<path>"),
        (
            true,
            "idea/s=skill.md",
            "--adopt idea/s=skill.md: the kind is template, rule or skill",
        ),
        (
            true,
            "skill/bad id=skill.md",
            "--adopt skill/bad id=skill.md: \"bad id\" is not an id",
        ),
        (
            true,
            "rule/R=skill.md",
            "--adopt rule/R=skill.md: that name is adopted twice",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = if direct {
            direct_scene(dir.path(), "rules")
        } else {
            scene(dir.path(), "rules", FILES)
        };
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let bin = forge(dir.path(), OPENS_ONE);
        let mut result = input.clone();
        result["adopt"][1] = json!(entry);
        let script = format!("echo rule > rule.md\nprintf '%s' '{result}' > .cm/result.json");
        let args: &[&str] = if direct { &["--direct"] } else { &[] };
        let out = run(
            (&api.url, &tokens),
            &work,
            "rules",
            args,
            &script,
            &[],
            Some(&bin),
        );
        assert!(!out.status.success(), "{entry}: {:?}", text(&out));
        assert!(text(&out).1.contains(message), "{entry}: {:?}", text(&out));
        assert_eq!(
            sh(&work, &["rev-parse", "HEAD"]),
            base,
            "{entry}: committed"
        );
        let origin = dir.path().join("origin.git");
        assert_eq!(origin_main(&work), base, "{entry}: main moved");
        assert_eq!(
            sh(&origin, &["for-each-ref", "refs/heads/card/"]),
            "",
            "{entry}: pushed a branch"
        );
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{entry}");
        assert!(
            sent[0].path.ends_with("/release"),
            "{entry}: {}",
            sent[0].path
        );
        assert!(
            sent[0].json()["reason"].as_str().unwrap().contains(message),
            "{entry}"
        );
    }
}

#[test]
fn a_work_result_reads_all_adopted_files_before_push() {
    for (script, message) in [
        ("", "holds no file skill.md"),
        (r"printf '\377' > skill.md", "is not UTF-8"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = direct_scene(dir.path(), "rules");
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let script = format!(
            "echo rule > rule.md\n{script}\nprintf '%s' '{ADOPTING_RESULT}' > .cm/result.json"
        );
        let out = run(
            (&api.url, &tokens),
            &work,
            "rules",
            &["--direct"],
            &script,
            &[],
            None,
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        assert_ne!(sh(&work, &["rev-parse", "HEAD"]), base);
        assert_eq!(origin_main(&work), base);
        let sent = results(&api);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].path.ends_with("/release"));
        let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
        assert!(
            reason.contains("skill.md") && reason.contains(message),
            "{reason}"
        );
    }
}

fn origin_main(work: &Path) -> String {
    sh(
        &work.join("../origin.git"),
        &["rev-parse", "refs/heads/main"],
    )
}

/// A runner's release kept unsent is sent again with the run token, the one it was made with.
#[test]
fn a_runner_release_kept_unsent_is_resent_with_its_token() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "review", FILES);
    let claimed = api(reply("review", "claim-1", &base, FAR), |_, _| None);
    let out = cm(
        &claimed.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "review",
            "--launch",
            "launch-1",
            "--card",
            "card-1",
            "--worktree",
            work.to_str().unwrap(),
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    token(&tokens, "demo", "run", None);
    let down = StandIn::start(|_, _| (503, problem("store", "down")));
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &down.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("CM_PATIENCE_SECONDS", "0")
        .args([
            "release",
            "--worktree",
            work.to_str().unwrap(),
            "--launch",
            "launch-1",
        ])
        .args(["--run", "--reason", "the session ended"])
        .output()
        .unwrap();
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    let up = StandIn::start(|_, _| (200, receipt("released")));
    let out = resend(&up.url, &tokens, &work);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = up.requests()[0].clone();
    assert_eq!(sent.path, "/v1/epochs/demo/claims/claim-1/release");
    let run = std::fs::read_to_string(tokens.join("demo/@run.jwt")).unwrap();
    assert_eq!(
        sent.header("authorization"),
        Some(format!("Bearer {}", run.trim()).as_str())
    );
}

/// While a report is kept unsent, nothing else is claimed or reported in the folder: each says
/// to resend it first, and sends nothing (C2, Ck25).
#[test]
fn nothing_is_claimed_or_reported_while_a_report_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, kept) = kept_after_a_push(dir.path());
    let api = StandIn::start(|_, _| (200, receipt("submitted")));
    let w = work.to_str().unwrap();
    for args in [
        vec![
            "submit",
            "--worktree",
            w,
            "--launch",
            "launch-1",
            "--summary",
            "s",
        ],
        vec![
            "submit",
            "--worktree",
            w,
            "--launch",
            "launch-1",
            "--commit",
            "HEAD",
        ],
        vec![
            "release",
            "--worktree",
            w,
            "--launch",
            "launch-1",
            "--reason",
            "r",
        ],
        vec![
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "lane-a",
            "--launch",
            "launch-2",
            "--card",
            "card-1",
            "--worktree",
            w,
        ],
    ] {
        let out = cm(&api.url, &tokens, &args);
        assert!(!out.status.success(), "{args:?}");
        assert!(
            text(&out).1.contains("cm work --resend --worktree"),
            "{args:?}: {:?}",
            text(&out)
        );
    }
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        "touch ran",
        &[],
        None,
    );
    assert!(!out.status.success());
    assert!(!work.join("ran").exists());
    assert!(api.requests().is_empty());
    assert_eq!(
        std::fs::read_to_string(work.join(".cm/unsent.json")).unwrap(),
        kept
    );
}

/// A push the origin refuses gives the claim back with Git's words, sends no submission, and
/// `cm work` fails.
#[test]
fn a_refused_push_gives_the_claim_back_with_gits_words() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    tool(
        &dir.path().join("origin.git/hooks"),
        "pre-receive",
        "echo 'no pushes today' >&2; exit 1",
    );
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), OPENS_ONE);
    let script = r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#;
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        script,
        &[],
        Some(&bin),
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1, "{:?}", text(&out));
    assert!(sent[0].path.ends_with("/release"));
    let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("no pushes today"), "{reason}");
}

/// A Git operation the command left in progress gives the claim back with what Git's state
/// says, and nothing is pushed.
#[test]
fn a_git_operation_the_command_left_gives_the_claim_back() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), OPENS_ONE);
    let script = r#"echo change > src.txt; git bisect start -q 2>/dev/null || git bisect start
printf '{"summary":"Change"}' > .cm/result.json"#;
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        script,
        &[],
        Some(&bin),
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/release"));
    let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
    assert!(
        reason.contains("BISECT_LOG says a Git operation is in progress"),
        "{reason}"
    );
    assert_eq!(
        sh(
            &dir.path().join("origin.git"),
            &["for-each-ref", "refs/heads/card/"]
        ),
        ""
    );
}

/// A direct push that Git reports failed after it landed is reported by `cm work` itself, as
/// the `--commit` line would: main holds the commit, so it is submitted.
#[test]
fn a_direct_push_that_may_have_landed_is_reported_by_cm_work_itself() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let real = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let bin = dir.path().join("bin");
    tool(
        &bin,
        "git",
        &format!(
            "case \" $* \" in *\" push --porcelain \"*) '{}' \"$@\"; echo 'fatal: the remote end hung up' >&2; exit 128 ;; esac\nexec '{}' \"$@\"",
            real.trim(),
            real.trim()
        ),
    );
    let script = r#"echo rule > rule.md; printf '{"summary":"Change","adopt":["rule/r=rule.md"]}' > .cm/result.json"#;
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &["--direct"],
        script,
        &[],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1].path, "/v1/revisions/rule/r?claim=claim-1");
    assert_eq!(sent[1].json()["text"], "rule\n");
    assert_eq!(sent[0].json(), sent[2].json());
    assert_eq!(
        sent[0].json()["revision"]["commit"],
        origin_main(&work).as_str()
    );
    assert!(text(&out).1.contains("may have landed"), "{:?}", text(&out));
}

/// A direct push can land even if Git then exits 1 without reporting a rejection.
#[test]
fn a_direct_push_that_lands_before_exit_one_submits_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = dir.path().join("bin");
    tool(
        &bin,
        "git",
        r#"export PATH="${PATH#*:}"
case " $* " in *" push --porcelain "*)
    git "$@" || exit $?
    echo 'push lost its reply' >&2
    exit 1
esac
exec git "$@""#,
    );
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &["--direct"],
        r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#,
        &[],
        Some(&bin),
    );
    let said = text(&out).1;
    assert!(out.status.success(), "{said}");
    assert!(said.contains("push lost its reply"), "{said}");
    assert!(said.contains("may have landed"), "{said}");
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/result"));
    let landed = origin_main(&work);
    assert_ne!(landed, base);
    assert_eq!(sent[0].json()["revision"]["commit"], landed);
}

/// A failed direct push that never landed gives back the claim. A final refusal
/// of that release prints the reason and leaves no report to resend.
#[test]
fn a_failed_direct_push_with_a_refused_release_keeps_no_report() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
    let api = api(reply("work", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/release")
            .then(|| (409, problem("no_open_claim", "another claim took the card")))
    });
    let bin = dir.path().join("bin");
    tool(
        &bin,
        "git",
        r#"case " $* " in *" push --porcelain "*) echo 'push did not land' >&2; exit 1 ;; esac
PATH="${PATH#*:}" exec git "$@""#,
    );
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &["--direct"],
        r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#,
        &[],
        Some(&bin),
    );
    let said = text(&out).1;
    assert!(!out.status.success(), "{said}");
    assert!(said.contains("push did not land"), "{said}");
    assert!(said.contains("refused no_open_claim"), "{said}");
    assert!(said.contains("another claim took the card"), "{said}");
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/release"));
    let body = sent[0].json();
    let reason = body["reason"].as_str().unwrap();
    assert!(reason.contains("is not on origin/main"), "{reason}");
    assert!(
        said.contains(&format!("the release's reason: {reason}")),
        "{said}"
    );
    assert_eq!(origin_main(&work), base);
    assert!(!work.join(".cm/unsent.json").exists());
}

#[test]
fn cm_work_starts_with_sigchld_restored() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let out = cm_work(
        &["perl", "-e", "$SIG{CHLD} = 'IGNORE'; exec @ARGV or die $!"],
        (&api.url, &tokens),
        &work,
        "lane-a",
        &["--direct"],
    )
    .args([
        "sh",
        "-c",
        r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#,
    ])
    .output()
    .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/result"));
}

/// Case table 1w, INT-4, TERM-4, HUP-4 and KILL-4 (design G): `cm work` ended by a signal while
/// its command runs takes the command's group with it, a process the command left there
/// included, whether or not `cm` could answer the signal. SIGINT, SIGTERM and SIGHUP are set to
/// their defaults first, since a test may inherit them ignored.
#[test]
fn a_signal_to_cm_work_kills_its_commands_group() {
    for signal in ["INT", "TERM", "HUP", "KILL"] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let defaults = r#"$SIG{$_} = "DEFAULT" for qw(INT TERM HUP); exec @ARGV or die"#;
        let mut cm = cm_work(
            &["perl", "-e", defaults],
            (&api.url, &tokens),
            &work,
            "lane-a",
            &[],
        )
        .args([
            "sh",
            "-c",
            "sleep 60 & echo $! > .cm/left.part; mv .cm/left.part .cm/left; sleep 60",
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
        let left = wait_for_worker(&mut cm, &work.join(".cm/left"));
        Command::new("kill")
            .args(["-s", signal, &cm.id().to_string()])
            .status()
            .unwrap();
        cm.wait().unwrap();
        assert!(
            !ended(&left),
            "{signal}: the command's group outlived cm work"
        );
    }
}

/// Case table 1w, E-1c and DISK-c-1 (design U): the usage sent is the last usage line this
/// run's command printed, read from the stream it passed through. An earlier run's copy is
/// never read, and a write that fails (a file-size limit, as a full disk fails it) loses none.
#[test]
fn usage_is_the_last_usage_line_this_run_printed() {
    let line = |n: u64| {
        format!(
            r#"{{"usage":{{"input_tokens":{n},"cached_input_tokens":{n},"output_tokens":{n}}}}}"#
        )
    };
    // E-1c: a read-only copy an earlier run left, holding its usage; this run prints none.
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let server = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let first = format!("echo '{}'; exit 3", line(7));
    let out = run(
        (&server.url, &tokens),
        &work,
        "lane-a",
        &[],
        &first,
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let copy = work.join(".cm/output.jsonl");
    std::fs::write(&copy, format!("{}\n", line(7))).unwrap();
    let mut mode = std::fs::metadata(&copy).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o444);
    std::fs::set_permissions(&copy, mode).unwrap();
    let out = run(
        (&server.url, &tokens),
        &work,
        "lane-a",
        &[],
        "exit 3",
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&server);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].json()["usage"]["output_tokens"], 7);
    assert!(sent[1].json().get("usage").is_none(), "{}", sent[1].json());
    let records = records(&tokens);
    assert_eq!(records.len(), 2);
    assert!(
        records
            .iter()
            .all(|r| r["launch"] == "launch-1" && r["model"].is_null() && r["cost_usd"].is_null())
    );
    assert!(records.iter().any(|r| r["usage"].is_null()));
    assert!(records.iter().any(|r| r["usage"]["output_tokens"] == 7));
    // DISK-c-1: a usage line, more output than the limit lets a file hold, then another.
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let server = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = format!(
        "echo '{}'; head -c 100000 /dev/zero | tr '\\0' x; echo; echo '{}'; exit 3",
        line(1),
        line(2)
    );
    let limited = ["sh", "-c", r#"trap '' XFSZ; ulimit -f 16; exec "$0" "$@""#];
    let out = cm_work(&limited, (&server.url, &tokens), &work, "lane-a", &[])
        .args(["sh", "-c", &script])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&server);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].json()["usage"]["output_tokens"],
        2,
        "{}",
        sent[0].json()
    );
}

/// Case table 1w, E-5c (design U): a command that cannot start is `cm work`'s own failure: the
/// claim is given back saying so, and `cm work` exits non-zero.
#[test]
fn a_command_that_cannot_start_gives_the_claim_back_and_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let missing = dir.path().join("no-such-harness");
    let out = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
        .arg(&missing)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/release"));
    let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("did not run"), "{reason}");
}

/// Case table 1w, INT-3b and DISK-f-3 (design F): a report kept while the write cannot finish
/// (the kernel ends `cm` inside it, or the write fails, as a full disk fails it) leaves no
/// `.cm/unsent.json`, so the folder is not stopped: the next `cm work` claims.
#[test]
fn a_kept_report_is_whole_or_absent() {
    // 170 findings: the result, compact, fits under a limit of 8 blocks, whether a block is 512
    // bytes (dash) or 1024 (bash); the kept report, indented, fits under neither.
    let findings = vec![json!({"row": "r", "text": ""}); 170];
    let result = json!({"verdict": "fix", "findings": findings, "blocked": null}).to_string();
    for (row, limit) in [
        ("killed inside the write", r#"ulimit -f 8; exec "$0" "$@""#),
        (
            "the write fails",
            r#"trap '' XFSZ; ulimit -f 8; exec "$0" "$@""#,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, judged) = scene(dir.path(), "review", FILES);
        let down = api(reply("review", "claim-1", &judged, FAR), |req, _| {
            req.path
                .ends_with("/result")
                .then(|| (503, problem("store", "down")))
        });
        let script = format!("{CODEX_COMMAND}\nprintf '%s' '{result}' > .cm/result.json");
        let out = cm_work(
            &["sh", "-c", limit],
            (&down.url, &tokens),
            &work,
            "review",
            &[],
        )
        .env("CM_PATIENCE_SECONDS", "0")
        .args(["sh", "-c", &script])
        .output()
        .unwrap();
        assert!(!out.status.success(), "{row}: {:?}", text(&out));
        assert!(
            results(&down).iter().any(|r| r.path.ends_with("/result")),
            "{row}"
        );
        assert!(
            !work.join(".cm/unsent.json").exists(),
            "{row}: a part file stops the folder"
        );
        let up = api(reply("review", "claim-1", &judged, FAR), |_, _| None);
        let out = run((&up.url, &tokens), &work, "review", &[], "true", &[], None);
        assert!(out.status.success(), "{row}: {:?}", text(&out));
        assert!(
            up.requests().iter().any(|r| r.path.ends_with("/claims")),
            "{row}"
        );
    }
}

/// Case table 1w, REF-6a, REF-6b, REF-6c, LOST-f and DISK-f-6 (design L): a report that does not
/// land, refused or kept or neither, says what it leaves: the card, and what a submission
/// pushed (the head and its pull request, or the commit on main) or a release's reason.
#[test]
fn an_undelivered_report_says_what_it_leaves() {
    let refuse = |what: &'static str, status: u16| {
        move |req: &Request, _: usize| {
            req.path
                .ends_with(what)
                .then(|| (status, problem("no_open_claim", "no open claim")))
        }
    };
    let change = r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#;
    // REF-6a: a pull-request card's submission refused after its push.
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let server = api(reply("work", "claim-1", &base, FAR), refuse("/result", 409));
    let bin = forge(dir.path(), OPENS_ONE);
    let out = run(
        (&server.url, &tokens),
        &work,
        "lane-a",
        &[],
        change,
        &[],
        Some(&bin),
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let head = sh(
        &dir.path().join("origin.git"),
        &["rev-parse", "refs/heads/card/demo/card-1"],
    );
    let said = text(&out).1;
    assert!(
        said.contains(&format!(
            "card card-1: {head} is pushed, with the pull request https://forge.example.invalid/o/r/pull/1"
        )),
        "REF-6a: {said}"
    );
    // REF-6b: a direct card's submission refused after its push.
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
    let server = api(reply("work", "claim-1", &base, FAR), refuse("/result", 404));
    let out = run(
        (&server.url, &tokens),
        &work,
        "lane-a",
        &["--direct"],
        change,
        &[],
        None,
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let said = text(&out).1;
    let on_main = format!("card card-1: {} is on main", origin_main(&work));
    assert!(said.contains(&on_main), "REF-6b: {said}");
    assert!(
        !said.lines().any(|l| l.starts_with("cm submit")),
        "REF-6b: {said}"
    );
    // REF-6c: a direct push that may have landed, sent again with --commit, then refused.
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = direct_scene(dir.path(), "lane-a");
    let server = api(reply("work", "claim-1", &base, FAR), refuse("/result", 404));
    let real = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap()
        .stdout;
    let real = String::from_utf8(real).unwrap();
    let real = real.trim();
    let bin = dir.path().join("bin");
    tool(
        &bin,
        "git",
        &format!(
            "case \" $* \" in *\" push --porcelain \"*) '{real}' \"$@\"; echo 'fatal: the remote end hung up' >&2; exit 128 ;; esac\nexec '{real}' \"$@\""
        ),
    );
    let out = run(
        (&server.url, &tokens),
        &work,
        "lane-a",
        &["--direct"],
        change,
        &[],
        Some(&bin),
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let said = text(&out).1;
    assert!(said.contains("may have landed"), "REF-6c: {said}");
    let on_main = format!("card card-1: {} is on main", origin_main(&work));
    assert!(said.contains(&on_main), "REF-6c: {said}");
    // LOST-f: a give-back after a refused push, kept unsent: Git's words above `unsent:`.
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    tool(
        &dir.path().join("origin.git/hooks"),
        "pre-receive",
        "echo 'no pushes today' >&2; exit 1",
    );
    let server = api(reply("work", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/release")
            .then(|| (503, problem("store", "down")))
    });
    let bin = forge(dir.path(), OPENS_ONE);
    let env = [("CM_PATIENCE_SECONDS", "0")];
    let out = run(
        (&server.url, &tokens),
        &work,
        "lane-a",
        &[],
        change,
        &env,
        Some(&bin),
    );
    let said = text(&out).1;
    assert!(last_line(&out).starts_with("unsent: "), "LOST-f: {said}");
    let before: Vec<&str> = said.lines().collect();
    assert!(
        before[..before.len() - 1]
            .iter()
            .any(|l| l.contains("no pushes today")),
        "LOST-f: {said}"
    );
    // DISK-f-6: a pull-request card's report that could be neither sent nor kept.
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let server = api(reply("work", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (503, problem("store", "down")))
    });
    let bin = forge(dir.path(), OPENS_ONE);
    let locked = format!("{change}; chmod a-w .cm");
    let out = run(
        (&server.url, &tokens),
        &work,
        "lane-a",
        &[],
        &locked,
        &env,
        Some(&bin),
    );
    Command::new("chmod")
        .arg("u+w")
        .arg(work.join(".cm"))
        .status()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(!work.join(".cm/unsent.json").exists());
    let head = sh(
        &dir.path().join("origin.git"),
        &["rev-parse", "refs/heads/card/demo/card-1"],
    );
    let said = text(&out).1;
    assert!(
        said.contains(&format!(
            "card card-1: {head} is pushed, with the pull request"
        )),
        "DISK-f-6: {said}"
    );
}

/// Case table 1w, N-7a (design T): a worker's summary that cites a `cmrn:` reference, in any
/// letter case, goes on no public forge. Nothing is committed, pushed or opened, and the claim
/// is given back saying why.
#[test]
fn a_summary_citing_a_cmrn_is_not_published() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), OPENS_ONE);
    let script = r#"echo change > src.txt
printf '{"summary":"Do cmrn:demo:card/card-1\\n\\nAs CMRN:demo:card/card-1 asks."}' > .cm/result.json"#;
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        script,
        &[],
        Some(&bin),
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    let origin = dir.path().join("origin.git");
    assert_eq!(sh(&origin, &["for-each-ref", "refs/heads/card/"]), "");
    let log = std::fs::read_to_string(dir.path().join("gh.log")).unwrap_or_default();
    assert!(!log.contains("POST"), "{log}");
    assert_eq!(
        sh(&work, &["rev-parse", "HEAD"]),
        base,
        "cm committed the summary"
    );
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/release"));
    let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("`cmrn:`"), "{reason}");
}

/// Whether `schema` meets a strict structured output's rules, as the Responses API applies them
/// to what Codex sends with `"strict": true` (Codex passes the file through as
/// `text.format.schema`): an object at the root and no composition anywhere, every object closed
/// with each of its keys required, and every value typed.
fn strict(schema: &Value, root: bool) -> Result<(), String> {
    let object = schema.as_object().ok_or("not an object")?;
    if root && object.get("type") != Some(&json!("object")) {
        return Err("the root is not an object".to_owned());
    }
    if ["oneOf", "anyOf", "allOf"]
        .iter()
        .any(|k| object.contains_key(*k))
    {
        return Err(format!("composed: {schema}"));
    }
    if object.get("type").is_none() {
        return Err(format!("no type: {schema}"));
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object) {
        if object.get("additionalProperties") != Some(&json!(false)) {
            return Err(format!("not closed: {schema}"));
        }
        let required = object.get("required").and_then(Value::as_array);
        for (key, value) in properties {
            if !required.is_some_and(|r| r.contains(&json!(key))) {
                return Err(format!("{key} is not required"));
            }
            strict(value, false)?;
        }
    }
    object
        .get("items")
        .map_or(Ok(()), |items| strict(items, false))
}

/// Case table 1w, S-1, S-2 and S-4 (design S): the schema laid out for each kind of card is one
/// Codex's `--output-schema` can send in strict mode.
#[test]
fn every_result_schema_is_a_strict_structured_output() {
    for kind in ["work", "bug", "review", "preflight", "ship"] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply(kind, "claim-1", &base, FAR), |_, _| None);
        let out = cm(
            &api.url,
            &tokens,
            &[
                "--epoch",
                "demo",
                "claim",
                "--lane",
                "lane-a",
                "--launch",
                "launch-1",
                "--card",
                "card-1",
                "--worktree",
                work.to_str().unwrap(),
            ],
        );
        assert!(out.status.success(), "{kind}: {:?}", text(&out));
        let text = std::fs::read_to_string(work.join(".cm/result.schema.json")).unwrap();
        let schema: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(strict(&schema, true), Ok(()), "{kind}: {schema}");
        if matches!(kind, "work" | "bug") {
            assert!(schema["properties"].get("blocked").is_none(), "{kind}");
            if kind == "bug" {
                assert_eq!(schema["required"], json!(["result", "reason", "ask"]));
            }
        } else {
            assert_eq!(
                schema["required"],
                json!(["verdict", "findings", "blocked"])
            );
            let blocked = &schema["properties"]["blocked"];
            assert_eq!(blocked["type"], json!(["string", "null"]));
            let description = blocked["description"].as_str().unwrap();
            assert!(
                description.contains("in place of a verdict"),
                "{description}"
            );
            assert!(
                description.contains("null if you checked anything"),
                "{description}"
            );
        }
        if kind == "work" {
            assert!(
                schema["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!("adopt"))
            );
            let adopt = &schema["properties"]["adopt"];
            assert_eq!(adopt["type"], json!(["array", "null"]));
            assert_eq!(adopt["items"], json!({"type": "string"}));
        } else {
            assert!(
                schema["properties"].get("adopt").is_none(),
                "{kind}: {schema}"
            );
        }
    }
}

/// Case table 1w, S-5 (design S): each result in the strict form a model writes, every key
/// present and the unused one null, reads as what it says.
#[test]
fn each_result_reads_in_its_strict_form() {
    for (row, kind, result, route, kind_sent) in [
        (
            "summary",
            "work",
            r#"{"summary":"Change","ask":null,"adopt":null}"#,
            "/result",
            "submission",
        ),
        (
            "work ask",
            "work",
            r#"{"summary":null,"ask":"q","adopt":null}"#,
            "/asks",
            "",
        ),
        (
            "bug result",
            "bug",
            r#"{"result":"none","reason":null,"ask":null}"#,
            "/result",
            "result",
        ),
        (
            "bug ask",
            "bug",
            r#"{"result":null,"reason":null,"ask":"q"}"#,
            "/asks",
            "",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply(kind, "claim-1", &base, FAR), |req, _| {
            req.path
                .ends_with("/result")
                .then(|| (200, receipt("submitted")))
        });
        let bin = forge(dir.path(), OPENS_ONE);
        let script = format!("echo change > src.txt; printf '%s' '{result}' > .cm/result.json");
        let out = run(
            (&api.url, &tokens),
            &work,
            "lane-a",
            &[],
            &script,
            &[],
            Some(&bin),
        );
        assert!(out.status.success(), "{row}: {:?}", text(&out));
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{row}");
        assert!(sent[0].path.ends_with(route), "{row}: {}", sent[0].path);
        if !kind_sent.is_empty() {
            assert_eq!(sent[0].json()["kind"], kind_sent, "{row}");
        }
        if kind_sent == "submission" {
            assert_eq!(sent[0].json()["adopts"], json!([]));
        }
    }
}

/// Case table 1w, REF-3b (the conductor's call): under `cm work`, a report refused for its token
/// or for this `cm`'s version after the push is kept for `--resend`, as the resend keeps it,
/// since a renewed token or a newer `cm` may be answered otherwise.
#[test]
fn a_token_or_upgrade_refusal_after_a_push_keeps_the_report() {
    let upgrade = json!({"code": "upgrade_required", "sentence": "this cm is too old",
        "min_client": "0.20.3"})
    .to_string();
    for (row, status, answer) in [
        (
            "token",
            401,
            problem("token_expired", "the token has expired"),
        ),
        ("upgrade", 426, upgrade),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), move |req, _| {
            req.path
                .ends_with("/result")
                .then(|| (status, answer.clone()))
        });
        let bin = forge(dir.path(), OPENS_ONE);
        let script = r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#;
        let out = run(
            (&api.url, &tokens),
            &work,
            "lane-a",
            &[],
            script,
            &[],
            Some(&bin),
        );
        assert!(!out.status.success(), "{row}: {:?}", text(&out));
        assert!(
            last_line(&out).starts_with("unsent: "),
            "{row}: {:?}",
            text(&out)
        );
        assert!(work.join(".cm/unsent.json").exists(), "{row}");
    }
}

/// Ruling 156's check on class F (review 6's R6-1): a folder has one live `cm`. A review
/// gate's worker whose lease was cut has written `accept`, changed a tracked file and left an
/// untracked one, and is still running when the session stops its `cm work`. The gate's next
/// claim starts in the same folder only once that `cm work` and its group have exited. Its
/// worker finds the judged commit, a clean tree and no result from before, and the verdict
/// posted is its own `fix`, under its own claim; nothing is posted for the earlier claim.
#[test]
fn a_successor_started_after_its_predecessor_exits_posts_its_own_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, judged) = scene(dir.path(), "review", FILES);
    let first = api(reply("review", "claim-1", &judged, FAR), |_, _| None);
    let defaults = r#"$SIG{$_} = "DEFAULT" for qw(INT TERM HUP); exec @ARGV or die"#;
    let earlier = r#"printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
echo earlier > src.txt; echo earlier > stray.txt
sleep 60 & echo $! > .cm/left.part; mv .cm/left.part .cm/left; sleep 60"#;
    let mut cm = cm_work(
        &["perl", "-e", defaults],
        (&first.url, &tokens),
        &work,
        "review",
        &[],
    )
    .args(["sh", "-c", earlier])
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .spawn()
    .unwrap();
    let left = wait_for_worker(&mut cm, &work.join(".cm/left"));
    Command::new("kill")
        .args(["-s", "TERM", &cm.id().to_string()])
        .status()
        .unwrap();
    cm.wait().unwrap();
    assert!(
        !ended(&left),
        "the earlier command's group outlived cm work"
    );
    let second = api(reply("review", "claim-2", &judged, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (200, receipt("judged")))
    });
    let later = format!(
        r#"test ! -e .cm/result.json || exit 7
test -z "$(git status --porcelain)" || exit 8
test "$(git rev-parse HEAD)" = {judged} || exit 9
{CODEX_COMMAND}
printf '{{"verdict":"fix","findings":[{{"row":"r1","text":"later"}}],"blocked":null}}' > .cm/result.json"#
    );
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &second.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("XDG_CONFIG_HOME", dir.path())
        .env("XDG_STATE_HOME", tokens.join("state"))
        .args(["--epoch", "demo", "work", "--lane", "review"])
        .args(["--launch", "launch-2", "--card", "card-1", "--worktree"])
        .arg(&work)
        .args(["--", "sh", "-c", &later])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(results(&first).is_empty());
    let sent = results(&second);
    let paths: Vec<&str> = sent.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(paths, ["/v1/epochs/demo/claims/claim-2/result"]);
    assert_eq!(sent[0].json()["verdict"], "fix");
    assert_eq!(sent[0].json()["findings"][0]["text"], "later");
}

/// Checkout can take longer than the behaviour we're timing. Wait for the
/// worker's first write, or fail if cm exits before it gets there.
fn wait_for_worker(cm: &mut std::process::Child, marker: &Path) -> String {
    let start = std::time::Instant::now();
    loop {
        match std::fs::read_to_string(marker) {
            Ok(text) if text.ends_with('\n') => return text,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("reading {marker:?}: {error}"),
        }
        if let Some(status) = cm.try_wait().unwrap() {
            panic!("cm exited ({status}) before the worker wrote {marker:?}");
        }
        if start.elapsed().as_secs() >= 180 {
            cm.kill().unwrap();
            cm.wait().unwrap();
            panic!("worker never wrote {marker:?}");
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Waits up to `seconds` for `done`.
fn wait_for(seconds: u64, done: impl Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    while !done() && start.elapsed().as_secs() < seconds {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    done()
}

/// Review 3's U1: once the worker has exited, a slow reader of cm's standard output changes
/// neither the usage sent nor the order of what is passed on. The worker prints a usage line,
/// more than the pipes hold while nobody reads, and a last usage line with no newline, and
/// fails; nobody reads cm's output until its report is in.
#[test]
fn a_slow_reader_of_cms_output_changes_no_usage() {
    let line = |n: u64| {
        format!(
            r#"{{"usage":{{"input_tokens":{n},"cached_input_tokens":{n},"output_tokens":{n}}}}}"#
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let server = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = format!(
        "echo '{}'; head -c 100000 /dev/zero | tr '\\0' x; echo; printf '%s' '{}'; exit 3",
        line(1),
        line(2)
    );
    let mut child = cm_work(&[], (&server.url, &tokens), &work, "lane-a", &[])
        .args(["sh", "-c", &script])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_for(60, || !results(&server).is_empty()));
    let mut shown = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut shown).unwrap();
    assert!(child.wait().unwrap().success());
    let sent = results(&server);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].json()["usage"]["output_tokens"],
        2,
        "{}",
        sent[0].json()
    );
    let at = |what: &str| shown.find(what).unwrap_or(usize::MAX);
    let (a, x, b) = (at(&line(1)), at(&"x".repeat(100_000)), at(&line(2)));
    assert!(a < x && x < b && b < usize::MAX, "{a} {x} {b}");
}

/// `value`'s fields in the order `keys` gives: the array serde would read into the same struct.
fn positional(value: &Value, keys: &[&str]) -> Value {
    keys.iter().map(|k| value[k].clone()).collect()
}

/// Review 5's R5-4, class H: a usage line whose counts are an array is no usage line. After a
/// real usage line it changes nothing, and alone, or as a bare array, it sends no usage.
#[test]
fn usage_written_as_an_array_is_no_usage() {
    let line = r#"{"usage":{"input_tokens":7,"cached_input_tokens":7,"output_tokens":7}}"#;
    for (row, printed, sent) in [
        (
            "after a real line",
            format!("{line}\n{{\"usage\":[90,0,12]}}"),
            Some(7),
        ),
        ("alone", r#"{"usage":[90,0,12]}"#.to_owned(), None),
        ("a bare array", "[[90,0,12]]".to_owned(), None),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let script = format!(
            "printf '%s\\n' '{}'\nprintf '{{\"ask\":\"q\"}}' > .cm/result.json",
            printed.replace('\n', "' '")
        );
        let out = run(
            (&api.url, &tokens),
            &work,
            "lane-a",
            &[],
            &script,
            &[],
            None,
        );
        assert!(out.status.success(), "{row}: {:?}", text(&out));
        let body = results(&api)[0].json();
        assert_eq!(
            body["usage"]["output_tokens"].as_u64(),
            sent,
            "{row}: {body}"
        );
    }
}

/// Review 5's R5-1, class H: a result written as an array, at its root or in a finding, does
/// not match its schema, so the claim is given back and nothing is posted for it.
#[test]
fn a_result_written_as_an_array_is_no_result() {
    for (lane, kind, result) in [
        ("review", "review", r#"["accept",[],null]"#),
        (
            "review",
            "review",
            r#"{"verdict":"fix","findings":[["r1","t"]],"blocked":null}"#,
        ),
        ("lane-a", "work", r#"["s",null]"#),
        ("triage", "bug", r#"["none",null,null]"#),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), lane, FILES);
        let api = api(reply(kind, "claim-1", &base, FAR), |_, _| None);
        let script = format!("printf '%s' '{result}' > .cm/result.json");
        let out = run((&api.url, &tokens), &work, lane, &[], &script, &[], None);
        assert!(out.status.success(), "{result}: {:?}", text(&out));
        let sent = results(&api);
        let paths: Vec<&str> = sent.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            ["/v1/epochs/demo/claims/claim-1/release"],
            "{result}"
        );
        let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
        assert!(
            reason.contains("is an array where an object belongs"),
            "{result}: {reason}"
        );
    }
}

/// Review 7's R7-1, class H: serde reads a one-key object holding `null` as the unit variant
/// it names, so `{"accept":null}` read as `accept`. A result whose word is written that way
/// does not write back as given, so the claim is given back and nothing is posted for it.
#[test]
fn a_word_written_as_an_object_is_no_result() {
    for (lane, kind, result) in [
        (
            "review",
            "review",
            r#"{"verdict":{"accept":null},"findings":[],"blocked":null}"#,
        ),
        ("triage", "bug", r#"{"result":{"resume":null},"ask":null}"#),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), lane, FILES);
        let api = api(reply(kind, "claim-1", &base, FAR), |_, _| None);
        let script = format!("printf '%s' '{result}' > .cm/result.json");
        let out = run((&api.url, &tokens), &work, lane, &[], &script, &[], None);
        assert!(out.status.success(), "{result}: {:?}", text(&out));
        let sent = results(&api);
        let paths: Vec<&str> = sent.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(
            paths,
            ["/v1/epochs/demo/claims/claim-1/release"],
            "{result}"
        );
        let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
        assert!(
            reason.contains("is an object where a string belongs"),
            "{result}: {reason}"
        );
    }
}

/// A review gate's report kept unsent, and the kept file's text.
fn kept_verdict(dir: &Path) -> (PathBuf, PathBuf, String) {
    let (work, tokens, base) = scene(dir, "review", FILES);
    let down = api(reply("review", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (503, problem("store", "down")))
    });
    let out = run(
        (&down.url, &tokens),
        &work,
        "review",
        &[],
        ACCEPT,
        &[("CM_PATIENCE_SECONDS", "0")],
        None,
    );
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    let kept = std::fs::read_to_string(work.join(".cm/unsent.json")).unwrap();
    (work, tokens, kept)
}

/// Class H, `.cm/unsent.json`: a kept report written as an array is refused and kept, and
/// nothing is sent for it.
#[test]
fn a_kept_report_written_as_an_array_is_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, kept) = kept_verdict(dir.path());
    let fields = [
        "signer", "epoch", "lane", "claim", "launch", "card", "report",
    ];
    let array = positional(&serde_json::from_str(&kept).unwrap(), &fields);
    std::fs::write(work.join(".cm/unsent.json"), array.to_string()).unwrap();
    let api = StandIn::start(|_, _| (200, receipt("judged")));
    let out = resend(&api.url, &tokens, &work);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("is an array where an object belongs"),
        "{:?}",
        text(&out)
    );
    assert!(api.requests().is_empty());
    assert!(work.join(".cm/unsent.json").exists());
}

/// Class H, the API's answers through the generated client: a receipt or a refusal written as
/// an array is no answer, so `--resend` keeps the report. Read positionally, the receipt
/// would have been taken and the refusal read as final, and the file removed either way.
#[test]
fn an_answer_written_as_an_array_is_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, kept) = kept_verdict(dir.path());
    let sorted = |v: Value| -> Value { v.as_object().unwrap().values().cloned().collect() };
    let closed =
        json!({"code": "claim_closed", "sentence": "the claim is closed", "card": "card-1"});
    let judged: Value = serde_json::from_str(&receipt("judged")).unwrap();
    for (row, status, answer) in [
        ("receipt", 200, sorted(judged)),
        ("refusal", 409, sorted(closed)),
    ] {
        std::fs::write(work.join(".cm/unsent.json"), &kept).unwrap();
        let api = StandIn::start(move |_, _| (status, answer.to_string()));
        let out = resend(&api.url, &tokens, &work);
        assert!(!out.status.success(), "{row}: {:?}", text(&out));
        assert!(
            last_line(&out).starts_with("unsent: "),
            "{row}: {:?}",
            text(&out)
        );
        assert!(
            text(&out).1.contains("is an array where an object belongs"),
            "{row}: {:?}",
            text(&out)
        );
        assert!(work.join(".cm/unsent.json").exists(), "{row}");
    }
}

/// Review 7's R7-1, `.cm/unsent.json`: a kept report whose signer, or whose verdict inside the
/// report, is written as a one-key object is refused and kept, and nothing is sent for it.
#[test]
fn a_kept_report_with_a_word_written_as_an_object_is_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, kept) = kept_verdict(dir.path());
    let kept: Value = serde_json::from_str(&kept).unwrap();
    let signer = kept["signer"].as_str().unwrap().to_owned();
    let mut by_signer = kept.clone();
    by_signer["signer"] = json!({ signer: null });
    let mut by_verdict = kept.clone();
    by_verdict["report"]["body"]["verdict"] = json!({"accept": null});
    for (row, file) in [("signer", by_signer), ("verdict", by_verdict)] {
        std::fs::write(work.join(".cm/unsent.json"), file.to_string()).unwrap();
        let api = StandIn::start(|_, _| (200, receipt("judged")));
        let out = resend(&api.url, &tokens, &work);
        assert!(!out.status.success(), "{row}: {:?}", text(&out));
        assert!(
            text(&out).1.contains("is an object where a string belongs"),
            "{row}: {:?}",
            text(&out)
        );
        assert!(api.requests().is_empty(), "{row}");
        assert!(work.join(".cm/unsent.json").exists(), "{row}");
    }
}

/// Review 7's R7-1, the API's answers through the generated client: a receipt whose verdict, or
/// a refusal whose code, is written as a one-key object is no answer, so `--resend` keeps the
/// report. serde would have taken the receipt and read the refusal as final.
#[test]
fn an_answer_with_a_word_written_as_an_object_is_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, kept) = kept_verdict(dir.path());
    let closed = json!({"code": {"claim_closed": null}, "sentence": "the claim is closed",
        "card": "card-1"});
    let mut judged: Value = serde_json::from_str(&receipt("judged")).unwrap();
    judged["receipt"]["verdict"] = json!({"accept": null});
    for (row, status, answer) in [("receipt", 200, judged), ("refusal", 409, closed)] {
        std::fs::write(work.join(".cm/unsent.json"), &kept).unwrap();
        let api = StandIn::start(move |_, _| (status, answer.to_string()));
        let out = resend(&api.url, &tokens, &work);
        assert!(!out.status.success(), "{row}: {:?}", text(&out));
        assert!(
            last_line(&out).starts_with("unsent: "),
            "{row}: {:?}",
            text(&out)
        );
        assert!(
            text(&out).1.contains("is an object where a string belongs"),
            "{row}: {:?}",
            text(&out)
        );
        assert!(work.join(".cm/unsent.json").exists(), "{row}");
    }
}

#[test]
fn spend_does_not_count_a_command_that_never_started() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let out = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
        .arg(work.join("missing-harness"))
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("did not run"));
    let rows = attempts(&tokens.join("state"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["stage"], "worker");
    assert_eq!(rows[0]["launch"], "launch-1");
    assert_eq!(rows[0]["status"], "spawn_failed");
    assert!(rows[0]["evidence"].is_null());
    assert!(results(&api)[0].path.ends_with("/release"));
    assert!(!tokens.join("state/cm/spend.jsonl").exists());
}

#[test]
fn spend_write_error_does_not_prevent_reporting() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    std::fs::create_dir_all(tokens.join("state/cm/spend.jsonl")).unwrap();
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        "exit 7",
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("could not record spend"));
    assert!(results(&api)[0].path.ends_with("/release"));
}

#[test]
fn spend_empty_and_malformed_local_history() {
    let home = tempfile::tempdir().unwrap();
    let spend = || {
        Command::new(env!("CARGO_BIN_EXE_cm"))
            .env("HOME", home.path())
            .env_remove("XDG_STATE_HOME")
            .env_remove("CM_TOKEN_DIR")
            .env_remove("CM_API")
            .args(["spend", "--json"])
            .output()
            .unwrap()
    };
    let out = spend();
    assert!(out.status.success(), "{:?}", text(&out));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["total"],
        json!({"runs":0,"unknown":0,"cost_usd":0.0})
    );
    let dir = home.path().join(".local/state/cm");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("spend.jsonl"), "{").unwrap();
    let out = spend();
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("spend.jsonl: line 1"),
        "{:?}",
        text(&out)
    );
}

/// This cm has the ship script does: a bare claim of one gives the claim back at once,
/// saying why, and fails.
#[test]
fn a_bare_claim_of_a_check_card_is_given_back() {
    let dir = tempfile::tempdir().unwrap();
    let (_work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("check", "claim-1", &base, FAR), |_, _| None);
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", "launch-1",
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("the ship script does"),
        "{:?}",
        text(&out)
    );
    let seen = api.requests();
    let [claim, release] = seen.as_slice() else {
        panic!("expected a claim and a release: {seen:?}");
    };
    assert!(claim.path.ends_with("/claims"));
    assert!(
        release.path.ends_with("/claims/claim-1/release"),
        "{}",
        release.path
    );
    let reason = release.json()["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("the ship script does"), "{reason}");
}

/// A worktree already laid out for the claim the API hands back again is reused without
/// setup, so a check card is refused at the claim itself: its worker never starts.
#[test]
fn a_cached_check_claim_never_starts_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let review = api(reply("review", "claim-1", &base, FAR), |_, _| None);
    let w = work.to_str().unwrap();
    let out = cm(
        &review.url,
        &tokens,
        &[
            "--epoch",
            "demo",
            "claim",
            "--lane",
            "lane-a",
            "--launch",
            "launch-1",
            "--card",
            "card-1",
            "--worktree",
            w,
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let path = work.join(".cm/claim.json");
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    file["card_kind"] = json!("check");
    std::fs::write(&path, file.to_string()).unwrap();
    let mut check = reply("check", "claim-1", &base, FAR);
    check["card"] = json!("card-1~review~1");
    check["repeated"] = json!(true);
    let api = api(check, |_, _| None);
    let ran = dir.path().join("ran");
    let script = format!("touch {}", ran.display());
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        &script,
        &[],
        None,
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(!ran.exists(), "the worker started");
    let seen = api.requests();
    let [claim, release] = seen.as_slice() else {
        panic!("expected a claim and a release: {seen:?}");
    };
    assert!(claim.path.ends_with("/claims"));
    let reason = release.json()["reason"].as_str().unwrap().to_owned();
    assert!(reason.contains("the ship script does"), "{reason}");
}

#[test]
fn unavailable_attempt_storage_cannot_stop_reporting_or_spend() {
    let mut ids = std::collections::BTreeSet::new();
    // Two failed starts with otherwise identical launch metadata need distinct IDs.
    for at_start in [true, true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let state = tokens.join("state/cm");
        if at_start {
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(state.join("attempts"), b"occupied").unwrap();
        }
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let script = r#"set -eu
dir=$XDG_STATE_HOME/cm/attempts
if test -d "$dir"; then mv "$dir" "$dir.kept"; fi
echo '{"type":"turn.completed","usage":{"input_tokens":7,"cached_input_tokens":2,"output_tokens":1}}'
echo '{"ask":"decision"}' > .cm/result.json"#;
        let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
        assert!(out.status.success(), "{:?}", text(&out));
        let error = text(&out).1;
        assert!(
            error.contains("could not record harness attempt"),
            "{error}"
        );
        assert!(
            error.contains(if at_start { "start" } else { "ending" }),
            "{error}"
        );
        assert!(results(&api)[0].path.ends_with("/asks"));
        assert_eq!(results(&api)[0].json()["usage"]["input_tokens"], 7);
        let row = &records(&tokens)[0];
        assert_eq!(row["usage"]["input_tokens"], 7);
        let stored = api
            .requests()
            .into_iter()
            .find(|r| r.path.ends_with("/runs"))
            .unwrap()
            .json();
        assert_eq!(stored["id"], row["delivery"]["id"]);
        assert_eq!(stored["input_tokens"], 7);
        let id = stored["id"].as_str().unwrap();
        assert_eq!(id.len(), 32);
        assert!(ids.insert(id.to_owned()));
    }
}

#[test]
fn partial_attempt_usage_stays_partial_without_changing_the_report() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = r#"echo '{"type":"turn.completed","usage":{"input_tokens":0,"reasoning_output_tokens":2}}'
echo '{"ask":"decision"}' > .cm/result.json"#;
    let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
    assert!(out.status.success(), "{:?}", text(&out));
    let rows = attempts(&tokens.join("state"));
    let usage = &rows[0]["evidence"]["usage"];
    assert_eq!(usage["input_tokens"], 0);
    assert_eq!(usage["reasoning_output_tokens"], 2);
    assert!(usage["output_tokens"].is_null() && usage["cached_input_tokens"].is_null());
    assert!(results(&api)[0].json()["usage"].is_null());
    assert!(records(&tokens)[0]["usage"].is_null());
}

#[test]
fn conflicting_final_usage_keeps_first_evidence_and_ordinary_last_usage() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = r#"echo '{"type":"turn.completed","usage":{"model":"observed","effort":"high","input_tokens":1,"cached_input_tokens":0,"output_tokens":0}}'
echo '{"type":"turn.completed","usage":{"input_tokens":9,"cached_input_tokens":0,"output_tokens":0}}'
echo '{"ask":"decision"}' > .cm/result.json"#;
    let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("conflicting harness final reports"));
    let rows = attempts(&tokens.join("state"));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["evidence"]["model"], "observed");
    assert_eq!(rows[0]["evidence"]["effort"], "high");
    assert_eq!(rows[0]["evidence"]["usage"]["input_tokens"], 1);
    let plain = cm_command()
        .env("XDG_STATE_HOME", tokens.join("state"))
        .args(["spend", "attempts"])
        .output()
        .unwrap();
    assert!(text(&plain).0.contains("launch launch-1 terminal exit 0"));
    assert_eq!(results(&api)[0].json()["usage"]["input_tokens"], 9);
    assert_eq!(records(&tokens)[0]["usage"]["input_tokens"], 9);
}

#[test]
fn workers_send_reports_with_a_newer_issuers_permissions() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use ed25519_dalek::{Signer, SigningKey, pkcs8::DecodePrivateKey};
    for (kind, script) in [("work", CHANGES), ("review", ACCEPT)] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), kind, FILES);
        let api = api(reply(kind, "claim-1", &base, FAR), |req, _| {
            req.path.ends_with("/result").then(|| {
                (
                    200,
                    receipt(if req.json()["kind"] == "submission" {
                        "submitted"
                    } else {
                        "judged"
                    }),
                )
            })
        });
        let file = tokens.join(format!("demo/{kind}.jwt"));
        let original = std::fs::read_to_string(&file).unwrap();
        let mut parts = original.split('.');
        let head = parts.next().unwrap();
        let mut claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts.next().unwrap()).unwrap())
                .unwrap();
        claims["scopes"]
            .as_array_mut()
            .unwrap()
            .push(json!("z:future:lane"));
        let key = SigningKey::from_pkcs8_pem(
            &std::fs::read_to_string(tokens.join("signing.pem")).unwrap(),
        )
        .unwrap();
        let signed = format!("{head}.{}", URL_SAFE_NO_PAD.encode(claims.to_string()));
        let signature = URL_SAFE_NO_PAD.encode(key.sign(signed.as_bytes()).to_bytes());
        let next = file.with_extension("next");
        std::fs::write(&next, format!("{signed}.{signature}")).unwrap();
        let bin = forge(dir.path(), OPENS_ONE);
        let out = run(
            (&api.url, &tokens),
            &work,
            kind,
            &[],
            &format!("mv '{}' '{}'\n{script}", next.display(), file.display()),
            &[],
            Some(&bin),
        );
        assert!(out.status.success(), "{kind} {:?}", text(&out));
        let sent = results(&api);
        assert_eq!(sent.len(), 1);
        assert!(sent[0].path.ends_with("/result"));
        assert_eq!(sent[0].claims(), claims);
    }
}

#[test]
fn an_unreadable_worker_grant_keeps_the_verdict_until_remint() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "review", FILES);
    let api = api(reply("review", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (200, receipt("judged")))
    });
    let file = tokens.join("demo/review.jwt");
    let script = format!("echo malformed > '{}'\n{ACCEPT}", file.display());
    let out = run(
        (&api.url, &tokens),
        &work,
        "review",
        &[],
        &script,
        &[],
        None,
    );
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    assert!(text(&out).1.contains("not a compact JWT"));
    assert!(results(&api).is_empty());
    let saved = work.join(".cm/unsent.json");
    assert!(saved.exists());
    token(&tokens, "demo", "work", Some("review"));
    let out = resend(&api.url, &tokens, &work);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(results(&api)[0].json()["verdict"], "accept");
    assert!(!saved.exists());
}
