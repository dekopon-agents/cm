//! `cm work` against a stand-in API inside the test and a stand-in worker command (a shell
//! script), and `cm work --resend` against each answer the API can give.

mod common;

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
    let store = std::sync::Mutex::new(Store::default());
    StandIn::start(move |req, n| {
        if req.path.ends_with("/claims") {
            return (200, claimed.to_string());
        }
        if let Some(answer) = report(req, n) {
            return answer;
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

const FILES: &[(&str, &str)] = &[(".gitignore", "/target/\n"), ("src.txt", "a\n")];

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

/// `cm work --resend` in `work`, with a patience of two seconds.
fn resend(url: &str, tokens: &Path, work: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .env("CM_PATIENCE_SECONDS", "2")
        .args(["work", "--resend", "--worktree"])
        .arg(work)
        .output()
        .unwrap()
}

/// The `gh` stand-in for a pull-request card whose list is empty: it opens one pull request
/// and reports it open at the worktree's `HEAD`.
const OPENS_ONE: &str = r#"case "$1 $2" in
"pr list") echo '[]' ;;
"pr create") echo https://forge.example.invalid/o/r/pull/1 ;;
"pr view") printf '{"url":"%s","headRefOid":"%s","isCrossRepository":false,"state":"OPEN"}\n' "$3" "$(git rev-parse HEAD)" ;;
*) exit 1 ;;
esac"#;

/// A folder holding `gh` as `script`, which logs every call to `gh.log` beside it.
fn forge(dir: &Path, script: &str) -> PathBuf {
    let bin = dir.join("bin");
    let log = dir.join("gh.log");
    tool(
        &bin,
        "gh",
        &format!("echo \"$*\" >> '{}'\n{script}", log.display()),
    );
    bin
}

fn results(api: &StandIn) -> Vec<Request> {
    api.requests()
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
/// left behind killed with its group.
#[test]
fn a_work_card_is_claimed_worked_and_submitted() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let bin = forge(dir.path(), OPENS_ONE);
    let script = r#"cat > .cm/seen
(sleep 60 2>/dev/null & echo $! > .cm/left)
echo 'the card'"'"'s work' > src.txt
echo '{"usage":{"input_tokens":9,"cached_input_tokens":9,"output_tokens":9}}'
echo '{"type":"turn.completed","usage":{"input_tokens":5,"cached_input_tokens":2,"output_tokens":3,"reasoning_output_tokens":1}}'
echo 'not json'
printf '{"summary":"Change src\\n\\nTested by hand."}' > .cm/result.json"#;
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

/// A work card's ask is filed with what the worker said, and its usage.
#[test]
fn an_ask_is_filed() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = r#"echo '{"usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":2}}'
printf '{"ask":"which database?"}' > .cm/result.json"#;
    let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/asks");
    assert_eq!(sent[0].json()["reason"], "which database?");
    assert_eq!(sent[0].json()["usage"]["output_tokens"], 2);
}

/// No result, a result its schema refuses, and a command that fails each give the claim back
/// with what is known, after the reap path is deleted, and `cm work` succeeds; no usage is
/// sent where the command printed none.
#[test]
fn no_result_or_a_failing_command_gives_the_claim_back_after_the_cleanup() {
    for (row, script, said) in [
        ("no result", "true", "left no result"),
        (
            "a key the schema lacks",
            r#"printf '{"summary":"s","extra":1}' > .cm/result.json"#,
            "does not match a work card's result",
        ),
        (
            "another kind's result",
            r#"printf '{"verdict":"accept","findings":[]}' > .cm/result.json"#,
            "does not match a work card's result",
        ),
        (
            "both of the pair",
            r#"printf '{"summary":"s","ask":"q"}' > .cm/result.json"#,
            "sets both of summary and ask, or neither",
        ),
        (
            "a failing command",
            r#"printf '{"summary":"s"}' > .cm/result.json; exit 3"#,
            "the worker's command failed: exit status: 3",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let target = work.join("target");
        let gone = std::sync::Arc::new(std::sync::Mutex::new(None));
        let seen = gone.clone();
        let api = api(reply("work", "claim-1", &base, FAR), move |req, _| {
            if req.path.ends_with("/release") {
                *seen.lock().unwrap() = Some(!target.exists());
            }
            None
        });
        let made = format!("mkdir -p target/debug; {script}");
        let out = run(
            (&api.url, &tokens),
            &work,
            "lane-a",
            &["--reap", "target"],
            &made,
            &[],
            None,
        );
        assert!(out.status.success(), "{row}: {:?}", text(&out));
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{row}");
        assert_eq!(
            sent[0].path, "/v1/epochs/demo/claims/claim-1/release",
            "{row}"
        );
        let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
        assert!(reason.contains(said), "{row}: {reason}");
        assert!(sent[0].json().get("usage").is_none(), "{row}");
        assert_eq!(
            *gone.lock().unwrap(),
            Some(true),
            "{row}: reaped after the report"
        );
    }
}

/// A command still running with ten minutes of the lease left is killed with everything in its
/// group, and the claim is given back saying so. A process that left the group holding the
/// output does not hold the report up.
#[test]
fn a_command_that_outlives_its_lease_is_killed_with_its_group() {
    for (row, script) in [
        (
            "in the group",
            "sleep 60 2>/dev/null & echo $! > .cm/left; sleep 60",
        ),
        (
            "out of the group",
            "perl -MPOSIX -e 'POSIX::setsid(); open(F, \">.cm/left\"); print F $$; close F; sleep 60' 2>/dev/null & sleep 60",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, now() + 600 + 2), |_, _| {
            None
        });
        let start = std::time::Instant::now();
        let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
        let left = std::fs::read_to_string(work.join(".cm/left")).unwrap_or_default();
        let still = ended(&left);
        assert!(out.status.success(), "{row}: {:?}", text(&out));
        assert!(
            start.elapsed().as_secs() < 30,
            "{row}: {:?}",
            start.elapsed()
        );
        let sent = results(&api);
        assert_eq!(sent.len(), 1, "{row}");
        assert!(sent[0].path.ends_with("/release"), "{row}");
        assert!(
            sent[0].json()["reason"]
                .as_str()
                .unwrap()
                .contains("ten minutes"),
            "{row}"
        );
        if row == "in the group" {
            assert!(!still, "{row}: the group was not killed");
        }
    }
}

/// A gate card's `fix` verdict is posted, with its findings, and is a success.
#[test]
fn a_verdict_is_posted_and_a_fix_is_a_success() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, judged) = scene(dir.path(), "review", FILES);
    let api = api(reply("review", "claim-1", &judged, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (200, receipt("judged")))
    });
    let script = r#"printf '{"verdict":"fix","findings":[{"row":"r1","text":"the test = missing"}]}' > .cm/result.json"#;
    let out = run((&api.url, &tokens), &work, "review", &[], script, &[], None);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    let body = sent[0].json();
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
    let out = run(
        (&api.url, &tokens),
        &work,
        "triage",
        &[],
        r#"printf '{"result":"none"}' > .cm/result.json"#,
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let body = results(&api)[0].json();
    assert_eq!(body["kind"], "result");
    assert_eq!(body["revision"]["commit"], base.as_str());
    assert!(body.get("result").is_none(), "{body}");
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
        &format!(
            r#"case "$1 $2 $3" in
"pr view 7") printf '{{"url":"{url}","headRefOid":"x","isCrossRepository":false,"state":"OPEN","headRefName":"card/demo/card-1"}}\n' ;;
"pr view {url}") printf '{{"url":"{url}","headRefOid":"%s","isCrossRepository":false,"state":"OPEN"}}\n' "$(git rev-parse HEAD)" ;;
*) exit 1 ;;
esac"#
        ),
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
    assert!(!log.contains("pr create"), "{log}");
}

/// A gate card whose worktree the command moved off the judged commit posts no verdict: the
/// claim is given back with what stopped it, and `cm work` fails.
#[test]
fn a_gate_whose_worktree_moved_gives_the_claim_back() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, _) = scene(dir.path(), "review", FILES);
    let judged = commit(&work, &[("src.txt", "b\n")], "the change under review");
    let api = api(reply("review", "claim-1", &judged, FAR), |_, _| None);
    let script = r#"git checkout -q --detach HEAD~1; printf '{"verdict":"accept","findings":[]}' > .cm/result.json"#;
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
        &["--reap", "target"],
        "touch ran",
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).0.contains("nothing claimable"),
        "{:?}",
        text(&out)
    );
    assert!(!work.join("ran").exists(), "the command ran");
    assert!(work.join("target/debug").exists(), "target was deleted");
    let seen = api.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].json()["card"], "card-1");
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
    let script = r#"test -f .cm/claim.json && test -f .cm/packet.md || exit 9
printf '{"verdict":"accept","findings":[]}' > .cm/result.json"#;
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
    assert_eq!(results(&api)[0].json()["verdict"], "accept");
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
        r#"printf '{"verdict":"accept","findings":[]}' > .cm/result.json"#,
        &[("CM_PATIENCE_SECONDS", "2")],
        None,
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    assert!(work.join(".cm/unsent.json").exists());
    assert!(work.join(".cm/result.json").exists());
    let lost = results(&down).last().unwrap().json();
    assert!(results(&down).len() >= 2, "sent again before it was kept");
    let up = StandIn::start(|_, _| (200, receipt("judged")));
    let out = resend(&up.url, &tokens, &work);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("judged"), "{:?}", text(&out));
    let seen = up.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/epochs/demo/claims/claim-1/result");
    assert_eq!(seen[0].json(), lost);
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
/// `cm work` runs no adopting card (its result names no file), so the worker's own
/// `cm submit --adopt` keeps it.
#[test]
fn an_adopting_submit_kept_unsent_registers_on_its_resend() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(
        dir.path(),
        "rules",
        &[(".gitignore", "/target/\n"), ("rules/r.md", "a rule\n")],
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
    let run = std::fs::read_to_string(tokens.join("demo/run.jwt")).unwrap();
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
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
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
    let script = r#"echo change > src.txt; printf '{"summary":"Change"}' > .cm/result.json"#;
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
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].json()["revision"]["commit"],
        origin_main(&work).as_str()
    );
    assert!(text(&out).1.contains("may have landed"), "{:?}", text(&out));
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
        let left = work.join(".cm/left");
        let start = std::time::Instant::now();
        while !left.exists() && start.elapsed().as_secs() < 20 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let left = std::fs::read_to_string(&left).unwrap();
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
    let result = json!({"verdict": "fix", "findings": findings}).to_string();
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
        let script = format!("printf '%s' '{result}' > .cm/result.json");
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
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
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
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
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
    assert!(!log.contains("pr create"), "{log}");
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
    for kind in ["work", "bug", "review"] {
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
            r#"{"summary":"Change","ask":null}"#,
            "/result",
            "submission",
        ),
        (
            "work ask",
            "work",
            r#"{"summary":null,"ask":"q"}"#,
            "/asks",
            "",
        ),
        (
            "bug result",
            "bug",
            r#"{"result":"none","ask":null}"#,
            "/result",
            "result",
        ),
        (
            "bug ask",
            "bug",
            r#"{"result":null,"ask":"q"}"#,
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

/// What a later claim leaves in the folder once it has it: its claim file names claim-2 of
/// launch-2, and its worker has staged `theirs.txt` and changed `src.txt`. `git` is the one
/// to run.
fn taken(git: &str) -> String {
    format!(
        r#"perl -0pi -e 's/"claim-1"/"claim-2"/; s/"launch-1"/"launch-2"/' .cm/claim.json
echo theirs > theirs.txt && {git} add theirs.txt && echo theirs > src.txt"#
    )
}

/// The later claim's folder as it left it: `HEAD` at `base`, `theirs.txt` staged and
/// `src.txt` changed.
fn left_alone(work: &Path, base: &str) {
    assert_eq!(sh(work, &["rev-parse", "HEAD"]), base);
    assert_eq!(sh(work, &["diff", "--cached", "--name-only"]), "theirs.txt");
    assert_eq!(sh(work, &["diff", "--name-only"]), "src.txt");
}

/// W1: a finisher whose lease was cut short, and whose folder a later claim took while its
/// command ran, reads no result there and stages, commits, pushes and reports nothing of it:
/// on a branch, detached, and with an ask.
#[test]
fn a_finisher_whose_folder_a_later_claim_took_leaves_it_alone() {
    for (row, more, result) in [
        ("branch", &[][..], r#"{"summary":"Their work"}"#),
        ("detached", &["--direct"][..], r#"{"summary":"Their work"}"#),
        ("ask", &[][..], r#"{"ask":"their question"}"#),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let bin = forge(dir.path(), OPENS_ONE);
        let script = format!(
            "echo mine > src.txt\n{}\nprintf '{result}' > .cm/result.json",
            taken("git")
        );
        let api_at = (api.url.as_str(), tokens.as_path());
        let out = run(api_at, &work, "lane-a", more, &script, &[], Some(&bin));
        assert!(!out.status.success(), "{row}: {:?}", text(&out));
        left_alone(&work, &base);
        let sent: Vec<String> = results(&api).into_iter().map(|r| r.path).collect();
        assert_eq!(sent, ["/v1/epochs/demo/claims/claim-1/release"], "{row}");
        assert_eq!(origin_main(&work), base, "{row}");
        let heads = sh(&work, &["ls-remote", "--heads", "origin"]);
        assert_eq!(heads.lines().count(), 1, "{row}: {heads}");
        assert!(!dir.path().join("gh.log").exists(), "{row}");
    }
}

/// R2's P1: a later claim's setup that comes while a finisher stages and commits waits for the
/// folder's lock, so the commit holds the finisher's change alone and nothing of the
/// successor's is published; through `cm work` on a branch, and `cm submit --worktree` detached.
#[test]
fn a_takeover_while_a_finisher_commits_waits_for_its_last_write() {
    for direct in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let real = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let real = real.trim();
        let done = dir.path().join("taken");
        // On the finisher's `git add --all`: a successor that takes the folder's lock as a
        // setup does, then the folder; a second for it to act before the staging goes on.
        let takeover = format!(
            "cd '{}' && {} && touch '{}'",
            work.display(),
            taken(real),
            done.display()
        );
        let bin = forge(dir.path(), OPENS_ONE);
        tool(
            &bin,
            "git",
            &format!(
                r#"case " $* " in *" add --all "*)
  lock=$('{real}' -C '{w}' rev-parse --path-format=absolute --git-path cm.lock)
  perl -MFcntl=:flock -e 'open my $l, ">>", shift or die; flock $l, LOCK_EX or die; system @ARGV' "$lock" sh -c "$TAKEOVER" </dev/null >/dev/null 2>&1 &
  sleep 1 ;;
esac
exec '{real}' "$@""#,
                w = work.display()
            ),
        );
        let out = match direct {
            false => {
                let api_at = (api.url.as_str(), tokens.as_path());
                let script =
                    r#"echo mine > src.txt; printf '{"summary":"My work"}' > .cm/result.json"#;
                run(
                    api_at,
                    &work,
                    "lane-a",
                    &[],
                    script,
                    &[("TAKEOVER", &takeover)],
                    Some(&bin),
                )
            }
            true => {
                let w = work.to_str().unwrap();
                let claim = [
                    "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", "launch-1",
                ];
                let more = ["--card", "card-1", "--worktree", w, "--direct"];
                let out = cm(&api.url, &tokens, &[&claim[..], &more[..]].concat());
                assert!(out.status.success(), "{:?}", text(&out));
                std::fs::write(work.join("src.txt"), "mine\n").unwrap();
                let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
                Command::new(env!("CARGO_BIN_EXE_cm"))
                    .env("CM_API", &api.url)
                    .env("CM_TOKEN_DIR", &tokens)
                    .env("PATH", path)
                    .env("TAKEOVER", &takeover)
                    .args([
                        "submit",
                        "--worktree",
                        w,
                        "--launch",
                        "launch-1",
                        "--summary",
                        "My work",
                    ])
                    .output()
                    .unwrap()
            }
        };
        let start = std::time::Instant::now();
        while !done.exists() && start.elapsed().as_secs() < 10 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(
            done.exists(),
            "{direct}: the successor never took the folder"
        );
        let mine = sh(&work, &["rev-parse", "HEAD"]);
        assert_ne!(mine, base, "{direct}: {:?}", text(&out));
        let files = sh(&work, &["show", "--name-only", "--format=", &mine]);
        assert_eq!(files, "src.txt", "{direct}: {:?}", text(&out));
        // Whether the finisher got as far as its push depends on when the successor came; what
        // reached origin is its own change either way.
        let origin = dir.path().join("origin.git");
        let published = sh(&origin, &["log", "--all", "--name-only", "--format="]);
        assert!(!published.contains("theirs.txt"), "{direct}: {published}");
        assert_eq!(
            sh(&work, &["diff", "--cached", "--name-only"]),
            "theirs.txt"
        );
    }
}

/// A finisher holding the folder's lock keeps a later claim's setup out until it lets go, so
/// the claim file it looked at stays its own throughout.
#[test]
fn a_later_claims_setup_waits_for_a_finisher_holding_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let mut second = reply("work", "claim-2", &base, FAR);
    second["generation"] = json!(2);
    let replies = [reply("work", "claim-1", &base, FAR), second];
    let claims = std::sync::atomic::AtomicUsize::new(0);
    let api = StandIn::start(move |req, _| match req.path.ends_with("/claims") {
        true => {
            let n = claims.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (200, replies[n.min(1)].to_string())
        }
        false => (200, receipt("released")),
    });
    let w = work.to_str().unwrap();
    let claim = |launch: &str| {
        let args = [
            "--epoch", "demo", "claim", "--lane", "lane-a", "--card", "card-1",
        ];
        cm(
            &api.url,
            &tokens,
            &[&args[..], &["--launch", launch, "--worktree", w]].concat(),
        )
    };
    let out = claim("launch-1");
    assert!(out.status.success(), "{:?}", text(&out));
    let lock = sh(
        &work,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "cm.lock",
        ],
    );
    let (locked, seen) = (dir.path().join("locked"), dir.path().join("seen"));
    let mut finisher = Command::new("perl")
        .current_dir(&work)
        .args([
            "-MFcntl=:flock",
            "-e",
            r#"my ($lock, $locked, $seen) = @ARGV; open my $l, ">>", $lock or die; flock $l, LOCK_EX or die;
open my $m, ">", $locked or die; close $m; sleep 3; system("cp", ".cm/claim.json", $seen) == 0 or die"#,
        ])
        .args([&lock, locked.to_str().unwrap(), seen.to_str().unwrap()])
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while !locked.exists() && start.elapsed().as_secs() < 10 {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let out = claim("launch-2");
    assert!(finisher.wait().unwrap().success());
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = std::fs::read_to_string(&seen).unwrap();
    assert!(seen.contains("\"claim-1\""), "{seen}");
    let now = std::fs::read_to_string(work.join(".cm/claim.json")).unwrap();
    assert!(now.contains("\"claim-2\""), "{now}");
}

/// The `git` this machine runs, for a stand-in that hands on to it.
fn real_git() -> String {
    let found = Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    String::from_utf8(found.stdout).unwrap().trim().to_owned()
}

/// A commit beside main, on origin's branch `theirs`, holding `theirs.txt`: what a later
/// claim's checkout puts in the folder.
fn theirs(work: &Path) -> String {
    sh(work, &["checkout", "-q", "-b", "theirs"]);
    std::fs::write(work.join("theirs.txt"), "theirs\n").unwrap();
    sh(work, &["add", "theirs.txt"]);
    sh(work, &["commit", "-q", "-m", "theirs"]);
    sh(work, &["push", "-q", "origin", "theirs"]);
    let at = sh(work, &["rev-parse", "HEAD"]);
    sh(work, &["checkout", "-q", "main"]);
    at
}

/// The folder's lock file, as cm names it.
fn lock_file(work: &Path) -> String {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "cm.lock",
    ];
    sh(work, &args)
}

/// Whether some process holds the folder's lock now: a try that does not wait.
fn locked(lock: &str) -> bool {
    let tried = Command::new("perl")
        .args([
            "-MFcntl=:flock",
            "-e",
            r#"open my $l, ">>", shift or die; exit(flock($l, LOCK_EX | LOCK_NB) ? 0 : 1)"#,
            lock,
        ])
        .status()
        .unwrap();
    tried.code() == Some(1)
}

/// Waits up to `seconds` for `done`.
fn wait_for(seconds: u64, done: impl Fn() -> bool) -> bool {
    let start = std::time::Instant::now();
    while !done() && start.elapsed().as_secs() < seconds {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    done()
}

/// The `gh` stand-in for a pull-request card that reads the pull request's head from what
/// origin's branch holds, not from the folder.
const OPENS_ON_ORIGIN: &str = r#"case "$1 $2" in
"pr list") echo '[]' ;;
"pr create") echo https://forge.example.invalid/o/r/pull/1 ;;
"pr view") printf '{"url":"%s","headRefOid":"%s","isCrossRepository":false,"state":"OPEN"}\n' "$3" "$(git ls-remote origin refs/heads/card/demo/card-1 | cut -f1)" ;;
*) exit 1 ;;
esac"#;

/// Review 3's W1: the commit a finisher pushes is the one it made, taken while the folder is
/// its claim's. A setup that takes the lock as setup does and moves the checkout, but leaves
/// the claim file as it found it (as an older cm's setup did until it wrote its own), comes the
/// moment the finisher lets go after its commit (on a branch, through `cm work`) or its rebase
/// (detached, through `cm submit --worktree`), and the finisher's look at `HEAD` waits for it.
#[test]
fn a_finisher_pushes_the_commit_it_made_when_a_later_setup_moves_the_folder() {
    for direct in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let other = theirs(&work);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let real = real_git();
        let (fired, moved) = (dir.path().join("fired"), dir.path().join("moved"));
        let mover = format!(
            "cd '{}' && '{real}' checkout -q --detach {other} && touch '{}'",
            work.display(),
            moved.display()
        );
        let bin = forge(dir.path(), OPENS_ON_ORIGIN);
        tool(
            &bin,
            "git",
            &format!(
                r#"case " $* " in
*" {on} "*)
  '{real}' "$@"; s=$?
  if [ ! -e '{fired}' ]; then
    touch '{fired}'
    lock=$('{real}' -C '{w}' rev-parse --path-format=absolute --git-path cm.lock)
    perl -MFcntl=:flock -e 'open my $l, ">>", shift or die; flock $l, LOCK_EX or die; system @ARGV' "$lock" sh -c "$MOVER" </dev/null >/dev/null 2>&1 &
  fi
  exit $s ;;
*"HEAD^{{commit}}"*)
  i=0
  while [ -e '{fired}' ] && [ ! -e '{moved}' ] && [ $i -lt 30 ]; do sleep 0.1; i=$((i+1)); done ;;
esac
exec '{real}' "$@""#,
                on = if direct { "rebase" } else { "commit" },
                fired = fired.display(),
                moved = moved.display(),
                w = work.display()
            ),
        );
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        let out = match direct {
            false => {
                let script =
                    r#"echo mine > src.txt; printf '{"summary":"My work"}' > .cm/result.json"#;
                let api_at = (api.url.as_str(), tokens.as_path());
                run(
                    api_at,
                    &work,
                    "lane-a",
                    &[],
                    script,
                    &[("MOVER", &mover)],
                    Some(&bin),
                )
            }
            true => {
                let w = work.to_str().unwrap();
                let claim = [
                    "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", "launch-1",
                ];
                let more = ["--card", "card-1", "--worktree", w, "--direct"];
                let out = cm(&api.url, &tokens, &[&claim[..], &more[..]].concat());
                assert!(out.status.success(), "{:?}", text(&out));
                std::fs::write(work.join("src.txt"), "mine\n").unwrap();
                Command::new(env!("CARGO_BIN_EXE_cm"))
                    .env("CM_API", &api.url)
                    .env("CM_TOKEN_DIR", &tokens)
                    .env("PATH", &path)
                    .env("MOVER", &mover)
                    .args(["submit", "--worktree", w, "--launch", "launch-1"])
                    .args(["--summary", "My work"])
                    .output()
                    .unwrap()
            }
        };
        assert!(
            wait_for(10, || moved.exists()),
            "{direct}: {:?}",
            text(&out)
        );
        let origin = dir.path().join("origin.git");
        let pushed = match direct {
            false => "refs/heads/card/demo/card-1",
            true => "refs/heads/main",
        };
        let files = sh(&origin, &["log", "--name-only", "--format=", pushed]);
        assert!(!files.contains("theirs.txt"), "{direct}: {files}");
        assert_eq!(
            sh(&origin, &["show", &format!("{pushed}:src.txt")]),
            "mine",
            "{direct}: {:?}",
            text(&out)
        );
        let sent = results(&api);
        let revision = &sent.last().unwrap().json()["revision"];
        let at = sh(&origin, &["rev-parse", pushed]);
        let named = match direct {
            false => &revision["head"],
            true => &revision["commit"],
        };
        assert_eq!(named, &json!(at), "{direct}: {:?}", text(&out));
    }
}

/// Review 3's W1, its crash: a later claim's setup killed between its checkout and its claim
/// file leaves no claim file an earlier finisher can act under. Here the later claim is a
/// gate's, whose checkout is forced to the commit it judges, and the earlier submit is
/// detached: it pushes nothing and reports nothing.
#[test]
fn a_setup_killed_after_its_checkout_leaves_nothing_an_earlier_finisher_can_push() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let other = theirs(&work);
    let mut second = reply("review", "claim-2", &other, FAR);
    second["generation"] = json!(2);
    let replies = [reply("work", "claim-1", &base, FAR), second];
    let claims = std::sync::atomic::AtomicUsize::new(0);
    let api = StandIn::start(move |req, _| match req.path.ends_with("/claims") {
        true => {
            let n = claims.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (200, replies[n.min(1)].to_string())
        }
        false => (200, receipt("released")),
    });
    let w = work.to_str().unwrap();
    let claim = |launch: &str, path: Option<&Path>| {
        let args = [
            "--epoch", "demo", "claim", "--lane", "lane-a", "--card", "card-1",
        ];
        let mut command = Command::new(env!("CARGO_BIN_EXE_cm"));
        command
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", &tokens)
            .args(args)
            .args(["--launch", launch, "--worktree", w, "--direct"]);
        if let Some(bin) = path {
            let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
            command.env("PATH", path);
        }
        command.output().unwrap()
    };
    let out = claim("launch-1", None);
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::write(work.join("src.txt"), "mine\n").unwrap();
    let real = real_git();
    let crash = dir.path().join("crash");
    tool(
        &crash,
        "git",
        &format!(
            r#"case " $* " in *" checkout "*" --detach "*)
  '{real}' "$@"; kill -9 $PPID; exit 0 ;;
esac
exec '{real}' "$@""#
        ),
    );
    let out = claim("launch-2", Some(&crash));
    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), other);
    let bin = forge(dir.path(), OPENS_ONE);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("PATH", path)
        .args(["submit", "--worktree", w, "--launch", "launch-1"])
        .args(["--summary", "My work"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(origin_main(&work), base, "{:?}", text(&out));
    let sent: Vec<String> = results(&api).into_iter().map(|r| r.path).collect();
    assert!(sent.iter().all(|p| !p.ends_with("/result")), "{sent:?}");
}

/// Review 3's R2 P1: a finisher killed while its Git writes leaves the folder locked until that
/// Git ends, so no later claim's setup comes between the dead finisher's staging and the folder.
#[test]
fn a_finisher_killed_mid_write_keeps_the_folder_locked_until_its_git_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let w = work.to_str().unwrap();
    let claim = [
        "--epoch", "demo", "claim", "--lane", "lane-a", "--launch", "launch-1",
    ];
    let more = ["--card", "card-1", "--worktree", w];
    let out = cm(&api.url, &tokens, &[&claim[..], &more[..]].concat());
    assert!(out.status.success(), "{:?}", text(&out));
    std::fs::write(work.join("src.txt"), "mine\n").unwrap();
    let (adding, added) = (dir.path().join("adding"), dir.path().join("added"));
    let real = real_git();
    let bin = forge(dir.path(), OPENS_ONE);
    tool(
        &bin,
        "git",
        &format!(
            r#"case " $* " in *" add --all "*)
  touch '{}'; sleep 2; '{real}' "$@"; s=$?; touch '{}'; exit $s ;;
esac
exec '{real}' "$@""#,
            adding.display(),
            added.display()
        ),
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let mut finisher = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("PATH", path)
        .args(["submit", "--worktree", w, "--launch", "launch-1"])
        .args(["--summary", "My work"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_for(10, || adding.exists()));
    finisher.kill().unwrap();
    finisher.wait().unwrap();
    let lock = lock_file(&work);
    let held = locked(&lock);
    assert!(wait_for(10, || added.exists()));
    assert!(
        held,
        "the lock went with the finisher while its git add ran"
    );
    assert!(wait_for(5, || !locked(&lock)), "the lock outlived the Git");
}

/// Review 3's W2: a cleanup holds the folder from its look at the claim file through its last
/// delete. A later claim's setup that comes while the delete runs gets the folder only once it
/// is done, so what its worker puts in the reap path stays; and a cleanup that comes after a
/// later setup took the folder skips, and its report is still sent.
#[test]
fn a_later_claim_gets_the_folder_only_after_a_cleanup_has_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let server = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let target = work.join("target");
    for d in 0..100 {
        let sub = target.join(format!("d{d}"));
        std::fs::create_dir_all(&sub).unwrap();
        for f in 0..300 {
            std::fs::write(sub.join(format!("f{f}")), "").unwrap();
        }
    }
    let lock = lock_file(&work);
    let seen = dir.path().join("seen");
    let successor = format!(
        r#"open my $l, ">>", "{lock}" or die; flock $l, LOCK_EX or die;
open my $s, ">", "{seen}" or die; print $s (-e "target" ? "there" : "gone"); close $s;
system("perl", "-0pi", "-e", 's/"claim-1"/"claim-2"/', ".cm/claim.json") == 0 or die;
mkdir "target"; open my $t, ">", "target/theirs.txt" or die; close $t"#,
        seen = seen.display()
    );
    let child = cm_work(
        &[],
        (&server.url, &tokens),
        &work,
        "lane-a",
        &["--reap", "target"],
    )
    .args(["sh", "-c", "exit 3"])
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::piped())
    .spawn()
    .unwrap();
    let deleting = || std::fs::read_dir(&target).map_or(true, |d| d.count() < 100);
    assert!(wait_for(30, deleting));
    let mut later = Command::new("perl")
        .current_dir(&work)
        .args(["-MFcntl=:flock", "-e", &successor])
        .spawn()
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(later.wait().unwrap().success());
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), "gone");
    assert!(target.join("theirs.txt").exists(), "{:?}", text(&out));
    assert!(!text(&out).1.contains("reap-failed"), "{:?}", text(&out));
    // The other order: a later setup has taken the folder when the cleanup comes.
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let server = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    std::fs::create_dir_all(work.join("target/d")).unwrap();
    let (lock, started) = (lock_file(&work), dir.path().join("started"));
    let setup = format!(
        r#"open my $l, ">>", "{lock}" or die; flock $l, LOCK_EX or die;
system("perl", "-0pi", "-e", 's/"claim-1"/"claim-2"/', ".cm/claim.json") == 0 or die;
open my $s, ">", "{started}" or die; close $s; sleep 2"#,
        started = started.display()
    );
    let script = format!(
        "perl -MFcntl=:flock -e '{}' </dev/null >/dev/null 2>&1 & sleep 1; exit 3",
        setup.replace('\'', r"'\''")
    );
    let out = cm_work(
        &[],
        (&server.url, &tokens),
        &work,
        "lane-a",
        &["--reap", "target"],
    )
    .args(["sh", "-c", &script])
    .output()
    .unwrap();
    assert!(started.exists(), "{:?}", text(&out));
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(work.join("target/d").exists());
    assert!(text(&out).1.contains("reap-skipped"), "{:?}", text(&out));
    let sent: Vec<String> = results(&server).into_iter().map(|r| r.path).collect();
    assert_eq!(sent, ["/v1/epochs/demo/claims/claim-1/release"]);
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

/// Review 3's W1 at the bug card's implicit `HEAD`: a later claim that takes the folder and
/// moves it to a newer commit on main while the finisher fetches (its claim file already
/// written) has nothing of its own posted as the bug card's result.
#[test]
fn a_bug_result_names_no_commit_a_later_claim_checked_out() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "triage", FILES);
    let api = api(reply("bug", "claim-1", &base, FAR), |_, _| None);
    let origin = dir.path().join("origin.git");
    sh(
        dir.path(),
        &["clone", "-q", origin.to_str().unwrap(), "other"],
    );
    let other = dir.path().join("other");
    sh(&other, &["config", "user.email", "o@example.invalid"]);
    sh(&other, &["config", "user.name", "o"]);
    let real = real_git();
    let (worked, fired) = (dir.path().join("worked"), dir.path().join("fired"));
    let mover = format!(
        r#"cd '{o}' && echo newer > newer.txt && '{real}' add newer.txt && '{real}' commit -q -m newer && '{real}' push -q origin HEAD:main
cd '{w}' && '{real}' fetch -q origin main && '{real}' checkout -q --detach FETCH_HEAD && perl -0pi -e 's/"claim-1"/"claim-2"/' .cm/claim.json"#,
        o = other.display(),
        w = work.display()
    );
    let bin = dir.path().join("bin");
    tool(
        &bin,
        "git",
        &format!(
            r#"case " $* " in *" fetch "*)
  if [ -e '{worked}' ] && [ ! -e '{fired}' ]; then touch '{fired}'; sh -c "$MOVER" </dev/null >/dev/null 2>&1; fi ;;
esac
exec '{real}' "$@""#,
            worked = worked.display(),
            fired = fired.display()
        ),
    );
    let script = format!(
        r#"printf '{{"result":"none"}}' > .cm/result.json; touch '{}'"#,
        worked.display()
    );
    let out = run(
        (&api.url, &tokens),
        &work,
        "triage",
        &[],
        &script,
        &[("MOVER", &mover)],
        Some(&bin),
    );
    assert!(fired.exists(), "{:?}", text(&out));
    assert_ne!(sh(&work, &["rev-parse", "HEAD"]), base);
    let sent: Vec<String> = results(&api).into_iter().map(|r| r.path).collect();
    assert_eq!(
        sent,
        ["/v1/epochs/demo/claims/claim-1/release"],
        "{:?}",
        text(&out)
    );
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
        ("review", "review", r#"["accept",[]]"#),
        (
            "review",
            "review",
            r#"{"verdict":"fix","findings":[["r1","t"]]}"#,
        ),
        ("lane-a", "work", r#"["s",null]"#),
        ("triage", "bug", r#"["none",null]"#),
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
        r#"printf '{"verdict":"accept","findings":[]}' > .cm/result.json"#,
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
