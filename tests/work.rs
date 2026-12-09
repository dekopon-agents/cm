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

/// `cm work` on `lane` for card-1 as launch-1 in `work`, with `more` options, running
/// `script` by `sh -c`, with `env` added and `bin` first on `PATH` when given. Each call names
/// the API and the token folder as `(url, tokens)`.
fn run(
    (url, tokens): (&str, &Path),
    work: &Path,
    lane: &str,
    more: &[&str],
    script: &str,
    env: &[(&str, &str)],
    bin: Option<&Path>,
) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cm"));
    command
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .envs(env.iter().copied());
    if let Some(bin) = bin {
        let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
        command.env("PATH", path);
    }
    command
        .args(["--epoch", "demo", "work", "--lane", lane])
        .args(["--launch", "launch-1", "--card", "card-1", "--worktree"])
        .arg(work)
        .args(more)
        .args(["--", "sh", "-c", script])
        .output()
        .unwrap()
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

/// Whether the process `pid` still ran, killing it if it did, so a test leaves nothing running.
fn ended(pid: &str) -> bool {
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
/// output passed through and copied, the last usage line, and a process the command left
/// behind killed with its group.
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
    let copy = std::fs::read_to_string(work.join(".cm/output.jsonl")).unwrap();
    assert!(copy.ends_with("not json\n"), "{copy}");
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
            "matches no result's schema",
        ),
        (
            "another kind's result",
            r#"printf '{"verdict":"accept","findings":[]}' > .cm/result.json"#,
            "is not a work card's result",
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
    let script = r#"echo 'a better rule' > rules/r.md
printf '{"summary":"Sharpen the rule","adopt":["rule/r=rules/r.md"]}' > .cm/result.json"#;
    let out = run(
        (&down.url, &tokens),
        &work,
        "rules",
        &["--direct"],
        script,
        &[("CM_PATIENCE_SECONDS", "0")],
        None,
    );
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
