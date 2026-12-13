//! `cm work` against a stand-in API inside the test and a stand-in worker command (a shell
//! script), and `cm work --resend` against each answer the API can give.

#![allow(clippy::disallowed_methods)]

mod common;
#[path = "work/operator.rs"]
mod operator;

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

/// A stand-in that uses `report`'s answer when it gives one. Otherwise it answers claims with
/// `claimed` and other calls as the service does, with receipts for releases and asks.
fn api(
    claimed: Value,
    report: impl Fn(&Request, usize) -> Option<(u16, String)> + Send + 'static,
) -> StandIn {
    let store = std::sync::Mutex::new(Store::default());
    StandIn::start(move |req, n| {
        if let Some(answer) = report(req, n) {
            return answer;
        }
        if req.path.ends_with("/claims") {
            return (200, claimed.to_string());
        }
        if let Some(answer) = store.lock().unwrap().answer(req) {
            return answer;
        }
        match req.path.rsplit('/').next() {
            Some("release") => (200, receipt("released")),
            Some("notes") => (200, receipt("noted")),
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
const MERGE_BRANCH: &str = "card/demo/card-1";

fn merge_scene(dir: &Path) -> (PathBuf, PathBuf, String, String) {
    let (work, tokens, _) = scene(dir, "merge", FILES);
    token(&tokens, "demo", "read", None);
    sh(&work, &["checkout", "-qb", MERGE_BRANCH]);
    std::fs::write(work.join("src.txt"), "reviewed\n").unwrap();
    sh(&work, &["commit", "-qam", "reviewed change"]);
    sh(&work, &["push", "-q", "origin", MERGE_BRANCH]);
    let accepted = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["checkout", "-q", "main"]);
    let main = commit(&work, &[("src.txt", "upstream\n")], "upstream change");
    (work, tokens, accepted, main)
}

fn merge_reply(accepted: &str) -> Value {
    let mut claim = reply("work", "claim-1", accepted, FAR);
    claim["target"]["base"]["from"] = json!("accepted");
    claim
}

const MERGE_FORGE: &str = r#"
branch=refs/heads/card/demo/card-1
head=$(git ls-remote origin "$branch" | cut -f1)
pull=https://forge.example.invalid/o/r/pull/1
state=${PULL_STATE:-OPEN}
case "$1 $2" in
"pr list") if [ "$state" = MISSING ]; then echo '[]'; exit 0; fi
    printf '[{"url":"%s","headRefOid":"%s","isCrossRepository":false,"state":"%s"}]\n' "$pull" "$head" "$state" ;;
"pr view") printf '{"url":"%s","headRefOid":"%s","isCrossRepository":false,"state":"%s","headRefName":"%s"}\n' "$pull" "$head" "$state" "${PULL_BRANCH:-${branch#refs/heads/}}" ;;
*) exit 1 ;;
esac"#;

const RESOLVE_MERGE: &str = r#"
set -eu
test "$(git branch --show-current)" = card/demo/card-1
test "$(git rev-parse HEAD)" = "$ACCEPTED"
test -z "$(git status --porcelain)"
if git merge --no-ff -m 'Merge main into this branch' origin/main; then exit 2; fi
test "$(git rev-parse MERGE_HEAD)" = "$(git rev-parse origin/main)"
printf '%s\n' "$RESOLUTION" > src.txt
git add src.txt
git commit -qm 'Merge main into this branch'
printf '{"summary":"Resolve the conflict"}' > .cm/result.json
"#;

fn assert_merge_requests(api: &StandIn, report: Option<&str>) {
    let requests = api.requests();
    let routes: Vec<_> = requests
        .iter()
        .map(|request| (request.method.as_str(), request.path.as_str()))
        .collect();
    assert_eq!(
        routes.len(),
        1 + usize::from(report.is_some()),
        "{routes:?}"
    );
    assert_eq!(routes[0].0, "POST");
    assert!(routes[0].1.ends_with("/merge/claims"), "{routes:?}");
    if let Some(report) = report {
        assert_eq!(routes[1].0, "POST");
        assert!(routes[1].1.ends_with(report), "{routes:?}");
    }
}

#[test]
fn a_merge_claim_needs_a_pull_request_worktree_and_submits_through_work() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, accepted, _) = merge_scene(dir.path());
    let api = api(merge_reply(&accepted), |_, _| None);
    let out = run(
        (&api.url, &tokens),
        &work,
        "merge",
        &["--direct"],
        "exit 0",
        &[],
        None,
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("needs a pull request worktree"));
    let out = cm(
        &api.url,
        &tokens,
        &[
            "--epoch", "demo", "submit", "--lane", "merge", "--claim", "claim-1", "--commit",
            &accepted,
        ],
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out)
            .1
            .contains("starting tip from this run of cm work")
    );
    assert!(api.requests().is_empty());
}

#[test]
fn standalone_merge_claims_are_refused_before_contacting_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, accepted, _) = merge_scene(dir.path());
    let api = api(merge_reply(&accepted), |_, _| None);
    for placement in [vec!["--worktree", work.to_str().unwrap()], vec![]] {
        let mut args = vec![
            "--epoch", "demo", "claim", "--lane", "merge", "--launch", "launch-1", "--card",
            "card-1",
        ];
        args.extend(placement);
        let out = cm(&api.url, &tokens, &args);
        assert!(api.requests().is_empty());
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(text(&out).1.contains("use `cm work`"), "{:?}", text(&out));
        assert!(!work.join(".cm/claim.json").exists());
    }
}

#[test]
fn a_merge_worker_submits_a_fast_forward_of_the_existing_branch() {
    for resolution in ["resolved", "upstream"] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, accepted, main) = merge_scene(dir.path());
        let origin = dir.path().join("origin.git");
        // Exercise checkout when the accepted branch is available only on origin.
        sh(&work, &["branch", "-D", MERGE_BRANCH]);
        let api = api(merge_reply(&accepted), |_, _| None);
        let bin = forge(dir.path(), MERGE_FORGE);
        let push_log = dir.path().join("push.log");
        let hook_log = dir.path().join("hook.log");
        sh(&work, &["config", "core.hooksPath", ".git/test-hooks"]);
        tool(
            &work.join(".git/test-hooks"),
            "pre-push",
            r#"test "$1" = origin && cat > "$HOOK_LOG""#,
        );
        tool(
            &bin,
            "git",
            r#"
PATH=${PATH#*:}
for arg do
    if [ "$arg" = push ]; then
        printf '%s\n' "$@" >> "$PUSH_LOG"
        break
    fi
done
exec git "$@"
"#,
        );
        let out = run(
            (&api.url, &tokens),
            &work,
            "merge",
            &["--start-note", "A review note meant for ordinary work"],
            RESOLVE_MERGE,
            &[
                ("ACCEPTED", &accepted),
                ("RESOLUTION", resolution),
                ("PUSH_LOG", push_log.to_str().unwrap()),
                ("HOOK_LOG", hook_log.to_str().unwrap()),
            ],
            Some(&bin),
        );
        assert!(out.status.success(), "{:?}", text(&out));
        let head = sh(&work, &["rev-parse", "HEAD"]);
        let parents = sh(&work, &["show", "-s", "--format=%P", &head]);
        assert_eq!(parents, format!("{accepted} {main}"));
        assert_eq!(sh(&origin, &["rev-parse", MERGE_BRANCH]), head);
        assert_eq!(
            sh(&origin, &["show", &format!("{head}:src.txt")]),
            resolution
        );
        let push = std::fs::read_to_string(&push_log).unwrap();
        assert_eq!(
            std::fs::read_to_string(&hook_log).unwrap(),
            format!("{head} {head} refs/heads/{MERGE_BRANCH} {accepted}\n")
        );
        assert!(
            push.lines()
                .any(|line| line == format!("{head}:refs/heads/{MERGE_BRANCH}")),
            "{push}"
        );
        assert!(
            !push.contains("--force") && !push.contains("\n-f\n") && !push.contains("\n+"),
            "{push}"
        );
        let sent = results(&api);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].json()["kind"], "submission");
        assert_eq!(sent[0].json()["revision"]["head"], head);
        let revision = sent[0].json()["revision"].clone();
        let patch = revision["patch"].as_str().unwrap();
        assert_eq!(patch.len(), 40, "the API requires 40 hex characters");
        assert!(patch.bytes().all(|b| b.is_ascii_hexdigit()), "{patch}");
        if resolution == "upstream" {
            assert_eq!(patch, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        }
        assert_eq!(
            sent[0].json()["revision"]["pull"],
            "https://forge.example.invalid/o/r/pull/1"
        );
        assert!(
            !std::fs::read_to_string(dir.path().join("gh.log"))
                .unwrap()
                .contains("pr create")
        );
        assert_merge_requests(&api, Some("/result"));
        let held: Value =
            serde_json::from_slice(&std::fs::read(work.join(".cm/claim.json")).unwrap()).unwrap();
        assert!(held.get("merge_start").is_none());
        assert!(!work.join(".cm/merge-submission.json").exists());
    }
}

fn fresh_merge_worktree(dir: &Path) -> PathBuf {
    sh(dir, &["clone", "-q", "origin.git", "fresh"]);
    let fresh = dir.join("fresh");
    sh(&fresh, &["config", "user.name", "t"]);
    sh(&fresh, &["config", "user.email", "t@example.invalid"]);
    fresh
}

fn next_merge_claim(accepted: &str) -> Value {
    let mut next = merge_reply(accepted);
    next["claim"] = json!("claim-2");
    next["generation"] = json!(2);
    next
}

#[test]
fn a_merge_review_fix_continues_from_the_previous_resolution_in_a_fresh_clone() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, accepted, main) = merge_scene(dir.path());
    let origin = dir.path().join("origin.git");
    let bin = forge(dir.path(), MERGE_FORGE);
    let first = api(merge_reply(&accepted), |_, _| None);
    let out = run(
        (&first.url, &tokens),
        &work,
        "merge",
        &[],
        RESOLVE_MERGE,
        &[("ACCEPTED", &accepted), ("RESOLUTION", "first resolution")],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_merge_requests(&first, Some("/result"));
    let merge = sh(&origin, &["rev-parse", MERGE_BRANCH]);
    assert_eq!(results(&first)[0].json()["revision"]["head"], merge);

    let fresh = fresh_merge_worktree(dir.path());
    let second = api(next_merge_claim(&accepted), |_, _| None);
    let out = run(
        (&second.url, &tokens),
        &fresh,
        "merge",
        &[],
        r#"set -eu
test "$(git rev-parse HEAD)" = "$PREVIOUS_MERGE"
test "$(git rev-parse HEAD^1)" = "$ACCEPTED"
printf 'reworked resolution\n' > src.txt
printf '{"summary":"Address review findings"}' > .cm/result.json
"#,
        &[("ACCEPTED", &accepted), ("PREVIOUS_MERGE", &merge)],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let head = sh(&origin, &["rev-parse", MERGE_BRANCH]);
    assert_eq!(sh(&origin, &["rev-parse", &format!("{head}^1")]), merge);
    assert_eq!(sh(&origin, &["rev-parse", &format!("{merge}^2")]), main);
    assert_eq!(
        sh(&origin, &["rev-parse", &format!("{head}^1^1")]),
        accepted
    );
    let reports = results(&second);
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].json()["revision"]["head"], head);
    assert_merge_requests(&second, Some("/result"));
}

#[test]
fn a_fresh_merge_claim_reports_the_pushed_merge_after_an_interruption() {
    use std::os::unix::process::ExitStatusExt;

    for interruption in ["kill", "git", "forge"] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, accepted, _) = merge_scene(dir.path());
        let origin = dir.path().join("origin.git");
        let forge_script = r#"
if [ "$1 $2" = 'pr view' ] && [ -n "${INTERRUPT:-}" ] &&
    [ "$(git ls-remote origin refs/heads/card/demo/card-1 | cut -f1)" != "$ACCEPTED" ]; then
    case "$INTERRUPT" in
        kill) kill -KILL "$PPID"; exit 0 ;;
        forge) echo 'lost forge reply' >&2; exit 1 ;;
    esac
fi"#;
        let bin = forge(dir.path(), &format!("{forge_script}\n{MERGE_FORGE}"));
        tool(
            &bin,
            "git",
            r#"
PATH=${PATH#*:}
for arg do
    if [ "$arg" = push ] && [ "${INTERRUPT:-}" = git ]; then
        git "$@" || exit $?
        echo 'lost push reply' >&2
        exit 1
    fi
done
exec git "$@"
"#,
        );
        let first = api(merge_reply(&accepted), |_, _| None);
        let out = run(
            (&first.url, &tokens),
            &work,
            "merge",
            &[],
            RESOLVE_MERGE,
            &[
                ("ACCEPTED", &accepted),
                ("RESOLUTION", "pushed"),
                ("INTERRUPT", interruption),
            ],
            Some(&bin),
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        if interruption == "kill" {
            assert_eq!(out.status.signal(), Some(9), "{:?}", text(&out));
            assert_merge_requests(&first, None);
        } else {
            let reason = if interruption == "git" {
                "lost push reply"
            } else {
                "lost forge reply"
            };
            assert!(text(&out).1.contains(reason), "{:?}", text(&out));
            assert_merge_requests(&first, Some("/release"));
        }
        let merge = sh(&origin, &["rev-parse", MERGE_BRANCH]);
        assert_ne!(merge, accepted);

        let fresh = fresh_merge_worktree(dir.path());
        let second = api(next_merge_claim(&accepted), |_, _| None);
        let out = run(
            (&second.url, &tokens),
            &fresh,
            "merge",
            &[],
            r#"set -eu
test "$(git rev-parse HEAD)" = "$PREVIOUS_MERGE"
printf '{"summary":"Submit the existing resolution"}' > .cm/result.json
"#,
            &[("PREVIOUS_MERGE", &merge)],
            Some(&bin),
        );
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(sh(&origin, &["rev-parse", MERGE_BRANCH]), merge);
        assert_merge_requests(&second, Some("/result"));
        assert_eq!(results(&second)[0].json()["revision"]["head"], merge);
    }
}

#[test]
fn a_merge_claim_starts_clean_from_origin_and_puts_local_work_aside() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, accepted, _) = merge_scene(dir.path());
    let origin = dir.path().join("origin.git");
    let bin = forge(dir.path(), MERGE_FORGE);
    sh(&work, &["checkout", "-q", MERGE_BRANCH]);
    sh(
        &work,
        &[
            "merge",
            "-q",
            "-s",
            "ours",
            "-m",
            "local trial",
            "origin/main",
        ],
    );
    let trial = sh(&work, &["rev-parse", "HEAD"]);
    let first = api(merge_reply(&accepted), |_, _| None);
    let out = run(
        (&first.url, &tokens),
        &work,
        "merge",
        &[],
        RESOLVE_MERGE,
        &[("ACCEPTED", &accepted), ("RESOLUTION", "published")],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_merge_requests(&first, Some("/result"));
    let backup = format!("{MERGE_BRANCH}-before-claim-1");
    assert!(text(&out).1.contains(&backup), "{:?}", text(&out));
    assert_eq!(sh(&work, &["rev-parse", &backup]), trial);
    let merge = sh(&origin, &["rev-parse", MERGE_BRANCH]);
    assert_ne!(merge, trial);
    assert_eq!(
        sh(&origin, &["show", &format!("{merge}:src.txt")]),
        "published"
    );

    std::fs::write(work.join("src.txt"), "unpushed fix\n").unwrap();
    sh(&work, &["commit", "-qam", "local fix"]);
    let fix = sh(&work, &["rev-parse", "HEAD"]);
    let second = api(next_merge_claim(&accepted), |_, _| None);
    let report_origin = r#"set -eu
test "$(git branch --show-current)" = card/demo/card-1
test "$(git rev-parse HEAD)" = "$PUSHED"
test -z "$(git status --porcelain --untracked-files=all)"
printf '{"summary":"Report the published merge"}' > .cm/result.json
"#;
    let out = run(
        (&second.url, &tokens),
        &work,
        "merge",
        &[],
        report_origin,
        &[("PUSHED", &merge)],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_merge_requests(&second, Some("/result"));
    let backup = format!("{MERGE_BRANCH}-before-claim-2");
    assert!(text(&out).1.contains(&backup), "{:?}", text(&out));
    assert_eq!(sh(&work, &["rev-parse", &backup]), fix);
    assert_eq!(sh(&origin, &["rev-parse", MERGE_BRANCH]), merge);
    assert_eq!(results(&second)[0].json()["revision"]["head"], merge);

    std::fs::write(work.join("src.txt"), "staged edit\n").unwrap();
    sh(&work, &["add", "src.txt"]);
    std::fs::write(work.join("src.txt"), "unstaged edit\n").unwrap();
    std::fs::write(work.join("untracked.txt"), "untracked file\n").unwrap();
    std::fs::write(work.join(".gitignore"), "/target/\n/hidden.log\n").unwrap();
    std::fs::write(
        work.join("hidden.log"),
        "hidden by an unstaged ignore rule\n",
    )
    .unwrap();
    let mut third = merge_reply(&accepted);
    third["claim"] = json!("claim-3");
    third["generation"] = json!(3);
    let third = api(third, |_, _| None);
    let out = run(
        (&third.url, &tokens),
        &work,
        "merge",
        &[],
        report_origin,
        &[("PUSHED", &merge)],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_merge_requests(&third, Some("/result"));
    assert_eq!(sh(&origin, &["rev-parse", MERGE_BRANCH]), merge);
    assert_eq!(results(&third)[0].json()["revision"]["head"], merge);
    assert!(
        sh(&work, &["stash", "list"])
            .contains("cm: left by card card-1, put aside for claim claim-3")
    );
    assert_eq!(sh(&work, &["show", "stash@{1}^2:src.txt"]), "staged edit");
    assert_eq!(sh(&work, &["show", "stash@{1}:src.txt"]), "unstaged edit");
    assert_eq!(
        sh(&work, &["show", "stash@{1}^3:untracked.txt"]),
        "untracked file"
    );
    assert_eq!(
        sh(&work, &["show", "stash@{0}^3:hidden.log"]),
        "hidden by an unstaged ignore rule"
    );
}

#[test]
fn a_merge_claim_stashes_files_revealed_by_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, accepted, _) = merge_scene(dir.path());
    let bin = forge(dir.path(), MERGE_FORGE);
    let origin = dir.path().join("origin.git");
    let first = api(merge_reply(&accepted), |_, _| None);
    let out = run(
        (&first.url, &tokens),
        &work,
        "merge",
        &[],
        RESOLVE_MERGE,
        &[("ACCEPTED", &accepted), ("RESOLUTION", "published")],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let merged = sh(&origin, &["rev-parse", MERGE_BRANCH]);

    std::fs::write(work.join(".gitignore"), "/target/\n/output.log\n").unwrap();
    sh(&work, &["commit", "-qam", "ignore local output"]);
    std::fs::write(work.join("output.log"), "private output\n").unwrap();
    assert_eq!(sh(&work, &["status", "--porcelain"]), "");
    let unpublished = sh(&work, &["rev-parse", "HEAD"]);
    let second = api(next_merge_claim(&accepted), |_, _| None);
    let out = run(
        (&second.url, &tokens),
        &work,
        "merge",
        &[],
        r#"set -eu
test "$(git rev-parse HEAD)" = "$MERGED"
test -z "$(git status --porcelain --untracked-files=all)"
test ! -e output.log
printf 'review fix\n' > src.txt
printf '{"summary":"Apply the review fix"}' > .cm/result.json
"#,
        &[("MERGED", &merged)],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_merge_requests(&second, Some("/result"));
    assert_eq!(
        sh(
            &work,
            &["rev-parse", &format!("{MERGE_BRANCH}-before-claim-2")]
        ),
        unpublished
    );
    assert!(
        sh(&work, &["stash", "list"])
            .contains("cm: left by card card-1, put aside for claim claim-2")
    );
    assert_eq!(
        sh(&work, &["show", "stash@{0}^3:output.log"]),
        "private output"
    );
    let pushed = sh(&origin, &["rev-parse", MERGE_BRANCH]);
    assert_eq!(sh(&origin, &["rev-parse", &format!("{pushed}^")]), merged);
    assert_eq!(
        sh(&origin, &["diff", "--name-only", &merged, &pushed]),
        "src.txt"
    );
}

#[test]
fn a_merge_worker_does_not_start_when_the_accepted_branch_moved() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, accepted, _) = merge_scene(dir.path());
    let origin = dir.path().join("origin.git");
    sh(&work, &["checkout", "-q", MERGE_BRANCH]);
    sh(
        &work,
        &["commit", "-q", "--allow-empty", "-m", "advance the branch"],
    );
    let moved = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["push", "-q", "origin", MERGE_BRANCH]);
    let api = api(merge_reply(&accepted), |_, _| None);
    let out = run(
        (&api.url, &tokens),
        &work,
        "merge",
        &[],
        "touch worker-ran",
        &[],
        None,
    );
    assert!(!out.status.success());
    assert!(!work.join("worker-ran").exists());
    assert_eq!(sh(&origin, &["rev-parse", MERGE_BRANCH]), moved);
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/release"));
    let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
    assert!(
        reason.contains(&moved) && reason.contains(&accepted),
        "{reason}"
    );
}

#[test]
fn a_merge_worker_rejects_a_non_merge_or_the_wrong_first_parent() {
    for script in [
        "git commit -q --allow-empty -m 'ordinary commit'",
        "git reset --hard origin/main; git merge -q -s ours -m 'reversed merge' \"$ACCEPTED\"",
        "git checkout -qb other origin/main; git commit -q --allow-empty -m 'not on main'; git checkout -q card/demo/card-1; git merge -q -s ours -m 'merged another branch' other",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, accepted, _) = merge_scene(dir.path());
        let api = api(merge_reply(&accepted), |_, _| None);
        let script = format!(
            "set -eu\n{script}\nprintf '{{\"summary\":\"Resolve the conflict\"}}' > .cm/result.json"
        );
        let bin = forge(dir.path(), MERGE_FORGE);
        let out = run(
            (&api.url, &tokens),
            &work,
            "merge",
            &[],
            &script,
            &[("ACCEPTED", &accepted)],
            Some(&bin),
        );
        assert!(!out.status.success());
        assert!(
            text(&out).1.contains("accepted head as its first parent"),
            "{:?}",
            text(&out)
        );
        assert_eq!(
            sh(&dir.path().join("origin.git"), &["rev-parse", MERGE_BRANCH]),
            accepted
        );
        assert_merge_requests(&api, Some("/release"));
        assert!(!dir.path().join("gh.log").exists());
    }
}

#[test]
fn a_merge_worker_cannot_overwrite_a_branch_that_moves_during_work() {
    for (advance, can_fast_forward) in [
        // A non-forced push alone would accept this move.
        (
            r#"moved=$(git rev-parse HEAD)
git commit -q --allow-empty -m 'worker follow-up'"#,
            true,
        ),
        (
            r#"moved=$(git commit-tree "$ACCEPTED^{tree}" -p "$ACCEPTED" -p origin/main -m 'concurrent update')"#,
            false,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, accepted, _) = merge_scene(dir.path());
        let api = api(merge_reply(&accepted), |_, _| None);
        let bin = forge(dir.path(), MERGE_FORGE);
        let script = format!(
            "{RESOLVE_MERGE}\n{advance}\ngit push -q origin \"$moved:refs/heads/{MERGE_BRANCH}\"\nprintf '%s' \"$moved\" > .cm/moved"
        );
        let out = run(
            (&api.url, &tokens),
            &work,
            "merge",
            &[],
            &script,
            &[("ACCEPTED", &accepted), ("RESOLUTION", "resolved")],
            Some(&bin),
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        let moved = std::fs::read_to_string(work.join(".cm/moved")).unwrap();
        let origin = dir.path().join("origin.git");
        assert_eq!(sh(&origin, &["rev-parse", MERGE_BRANCH]), moved);
        assert_merge_requests(&api, Some("/release"));
        let reason = results(&api)[0].json()["reason"]
            .as_str()
            .unwrap()
            .to_owned();
        if can_fast_forward {
            assert!(
                reason.contains("during the merge claim")
                    && reason.contains(&accepted)
                    && reason.contains(&moved),
                "{reason}"
            );
        } else {
            assert!(reason.contains("[rejected] (non-fast-forward)"), "{reason}");
        }
    }
}

#[test]
fn a_merge_worker_refuses_a_branch_move_at_push() {
    for position in ["HEAD^", "HEAD"] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, accepted, _) = merge_scene(dir.path());
        let api = api(merge_reply(&accepted), |_, _| None);
        let bin = forge(dir.path(), MERGE_FORGE);
        let origin = dir.path().join("origin.git");
        tool(
            &bin,
            "git",
            r#"
set -eu
PATH=${PATH#*:}
for arg do
    if [ "$arg" = push ]; then
        moved=$(git -C "$WORK" rev-parse "$POSITION")
        git -C "$WORK" push -q origin "$moved:refs/heads/card/demo/card-1"
        printf '%s' "$moved" > "$WORK/.cm/moved"
        break
    fi
done
exec git "$@"
"#,
        );
        let script = format!("{RESOLVE_MERGE}\ngit commit -q --allow-empty -m 'worker follow-up'");
        let out = run(
            (&api.url, &tokens),
            &work,
            "merge",
            &[],
            &script,
            &[
                ("ACCEPTED", &accepted),
                ("RESOLUTION", "resolved"),
                ("WORK", work.to_str().unwrap()),
                ("POSITION", position),
            ],
            Some(&bin),
        );
        assert!(!out.status.success(), "{position}: {:?}", text(&out));
        let moved = std::fs::read_to_string(work.join(".cm/moved")).unwrap();
        assert_eq!(sh(&origin, &["rev-parse", MERGE_BRANCH]), moved);
        assert_merge_requests(&api, Some("/release"));
        let report = results(&api)[0].json();
        let reason = report["reason"].as_str().unwrap();
        assert!(reason.contains("during the merge claim"), "{reason}");
        assert!(
            reason.contains(&accepted) && reason.contains(&moved),
            "{reason}"
        );
    }
}

#[test]
fn a_merge_worker_requires_an_open_pull_before_pushing() {
    for (number, state, why) in [
        (Some(1), "CLOSED", "the card adopts is CLOSED"),
        (None, "CLOSED", "was closed without a merge"),
        (None, "MISSING", "has no open pull request"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, accepted, _) = merge_scene(dir.path());
        let mut claim = merge_reply(&accepted);
        if let Some(number) = number {
            claim["target"]["pull"] = json!(number);
        }
        let api = api(claim, |_, _| None);
        let bin = forge(dir.path(), MERGE_FORGE);
        let out = run(
            (&api.url, &tokens),
            &work,
            "merge",
            &[],
            RESOLVE_MERGE,
            &[
                ("ACCEPTED", &accepted),
                ("RESOLUTION", "resolved"),
                ("PULL_STATE", state),
            ],
            Some(&bin),
        );
        assert!(!out.status.success(), "{:?}", text(&out));
        assert_ne!(sh(&work, &["rev-parse", "HEAD"]), accepted);
        let origin = dir.path().join("origin.git");
        assert_eq!(sh(&origin, &["rev-parse", MERGE_BRANCH]), accepted);
        assert_merge_requests(&api, Some("/release"));
        let reason = results(&api)[0].json()["reason"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(reason.contains(why), "{reason}");
        let calls = std::fs::read_to_string(dir.path().join("gh.log")).unwrap();
        assert_eq!(calls.lines().count(), 1, "{calls}");
        assert!(calls.starts_with(if number.is_some() {
            "pr view"
        } else {
            "pr list"
        }));
    }
}

#[test]
fn a_merge_worker_cannot_push_to_a_different_repository_from_origin() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, accepted, _) = merge_scene(dir.path());
    sh(
        dir.path(),
        &["clone", "-q", "--bare", "origin.git", "other.git"],
    );
    let other = dir.path().join("other.git");
    sh(
        &work,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            other.to_str().unwrap(),
        ],
    );
    let api = api(merge_reply(&accepted), |_, _| None);
    let bin = forge(dir.path(), MERGE_FORGE);
    let out = run(
        (&api.url, &tokens),
        &work,
        "merge",
        &[],
        RESOLVE_MERGE,
        &[("ACCEPTED", &accepted), ("RESOLUTION", "resolved")],
        Some(&bin),
    );
    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&other, &["rev-parse", MERGE_BRANCH]), accepted);
    assert!(
        text(&out).1.contains("give origin one URL"),
        "{:?}",
        text(&out)
    );
    assert_merge_requests(&api, Some("/release"));
    assert!(!dir.path().join("gh.log").exists());
}

#[test]
fn the_ship_worker_result_schema_and_report_allow_conflict() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "ship", FILES);
    let api = api(reply("ship", "claim-1", &base, FAR), |req, _| {
        req.path
            .ends_with("/result")
            .then(|| (200, receipt("judged")))
    });
    let out = run(
        (&api.url, &tokens),
        &work,
        "ship",
        &[],
        r#"printf '{"verdict":"conflict","findings":[]}' > .cm/result.json"#,
        &[],
        None,
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let schema: Value =
        serde_json::from_slice(&std::fs::read(work.join(".cm/result.schema.json")).unwrap())
            .unwrap();
    assert_eq!(
        schema["properties"]["verdict"]["enum"],
        json!(["accept", "fix", "conflict"])
    );
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/result"));
    assert_eq!(sent[0].json()["verdict"], "conflict");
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
    api.requests()
        .into_iter()
        .filter(|r| {
            r.method != "GET" && !r.path.ends_with("/claims") && !r.path.ends_with("/notes")
        })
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

/// A missing or invalid result gives the claim back with the command's exit and the result's
/// problem, after cleanup. An earlier attempt's result has already been cleared.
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
            r#"printf '{"verdict":"accept","findings":[]}' > .cm/result.json; exit 1"#,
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
        if !reason.contains(ended) || !reason.contains(said) {
            wrong_reasons.push(format!(
                "{row}: expected {ended:?} and {said:?}, got {reason:?}"
            ));
        }
        assert!(sent[0].json().get("usage").is_none(), "{row}");
        assert_eq!(
            *gone.lock().unwrap(),
            Some(true),
            "{row}: reaped after the report"
        );
    }
    assert!(wrong_reasons.is_empty(), "{}", wrong_reasons.join("\n"));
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
        let reason = sent[0].json()["reason"].as_str().unwrap().to_owned();
        assert!(reason.contains("ten minutes"), "{row}: {reason}");
        assert!(reason.contains("left no result"), "{row}: {reason}");
        if row == "in the group" {
            assert!(!still, "{row}: the group was not killed");
        }
    }
}

/// The cutoff kills a worker still running after it wrote a valid result. Its work is submitted
/// in the time left on the lease.
#[test]
fn a_summary_written_before_the_lease_cutoff_is_submitted() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let cutoff = now() + 5;
    let lease = cutoff + 600;
    let api = api(reply("work", "claim-1", &base, lease), |_, _| None);
    let bin = forge(dir.path(), OPENS_ONE);
    let script = r#"echo done > src.txt
printf '{"summary":"Finish the work"}' > .cm/result.json
exec sleep 60"#;
    let start = std::time::Instant::now();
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
    assert!(start.elapsed().as_secs() < 30, "{:?}", start.elapsed());
    assert!((cutoff..lease).contains(&now()));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/result");
    assert_eq!(sent[0].json()["kind"], "submission");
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
    let script = r#"printf '{"verdict":"fix","findings":[{"row":"r1","text":"the test = missing"}]}' > .cm/result.json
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
fn a_bug_cards_resume_is_posted_after_exit_one() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "triage", FILES);
    let api = api(reply("bug", "claim-1", &base, FAR), |_, _| None);
    let script = r#"printf '{"result":"resume"}' > .cm/result.json; exit 1"#;
    let out = run((&api.url, &tokens), &work, "triage", &[], script, &[], None);
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/v1/epochs/demo/claims/claim-1/result");
    let body = sent[0].json();
    assert_eq!(body["kind"], "result");
    assert_eq!(body["revision"]["commit"], base.as_str());
    assert_eq!(body["result"], "resume");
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
"pr view {url}") printf '{{"url":"{url}","headRefOid":"%s","isCrossRepository":false,"state":"OPEN","title":"More","body":"More"}}\n' "$(git rev-parse HEAD)" ;;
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
    assert!(
        !log.contains("pr create") && !log.contains("pr edit"),
        "{log}"
    );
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
    let earlier = r#"printf '{"verdict":"accept","findings":[]}' > .cm/result.json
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
    assert!(wait_for(20, || work.join(".cm/left").exists()));
    let left = std::fs::read_to_string(work.join(".cm/left")).unwrap();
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
printf '{{"verdict":"fix","findings":[{{"row":"r1","text":"later"}}]}}' > .cm/result.json"#
    );
    let out = Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", &second.url)
        .env("CM_TOKEN_DIR", &tokens)
        .env("XDG_CONFIG_HOME", dir.path())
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

/// Review 7's R7-1, class H: serde reads a one-key object holding `null` as the unit variant
/// it names, so `{"accept":null}` read as `accept`. A result whose word is written that way
/// does not write back as given, so the claim is given back and nothing is posted for it.
#[test]
fn a_word_written_as_an_object_is_no_result() {
    for (lane, kind, result) in [
        (
            "review",
            "review",
            r#"{"verdict":{"accept":null},"findings":[]}"#,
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
