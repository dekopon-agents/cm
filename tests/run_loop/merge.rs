//! Merge work starts in the loop, against an existing conflicting pull request.
use super::*;

pub(super) const BRANCH: &str = "card/demo/card-1";
/// Runs after [`REST`]. The branch has a merged pull request too, newer than the card's.
pub(super) const FORGE: &str = r#"
set -eu
echo "$*" >> "$HOME/gh.log"
branch=card/demo/card-1
head=$(git ls-remote origin "refs/heads/$branch" | cut -f1)
state=${PULL_STATE:-OPEN}
case $call in
list) if [ "$state" = MISSING ]; then echo '[]'; exit 0; fi
    echo "[$(title='"Another change"'; pull 2 "$head" MERGED),"
    title='"Resolve the conflict"' body='"Resolve the conflict"'
    echo "$(pull 1 "$head" "$state")]" ;;
read)
    if [ "$head" != "$ACCEPTED" ]; then
        case "${INTERRUPT:-}" in
            kill) kill -KILL "$PPID"; exit 0 ;;
            forge) echo 'lost forge reply' >&2; exit 1 ;;
        esac
    fi
    title='"Resolve the conflict"' body='"Resolve the conflict"'
    pull "$number" "$head" "$state" ;;
*) exit 1 ;;
esac"#;

pub(super) const RESOLVE: &str = r#"
set -eu
test "$1 $2" = "model-a high"
test "$(git config remote.origin.url)" = git@github.com:o/r.git
test "$(git branch --show-current)" = card/demo/card-1
test "$(git rev-parse HEAD)" = "$ACCEPTED"
test -z "$(git status --porcelain)"
if git merge --no-ff -m 'Merge main into this branch' origin/main; then exit 2; fi
test "$(git rev-parse MERGE_HEAD)" = "$(git rev-parse origin/main)"
printf '%s\n' "${RESOLUTION:-resolved}" > source
git add source
git commit -qm 'Merge main into this branch'
printf '{"summary":"Resolve the conflict"}' > .cm/result.json
"#;

pub(super) struct Scene {
    pub(super) rig: Rig,
    pub(super) accepted: String,
    pub(super) main: String,
    /// What the API shows of the card. With none, a card with no history.
    pub(super) view: Option<Value>,
}

pub(super) struct Attempt {
    pub(super) tree: PathBuf,
    pub(super) log: String,
    pub(super) reports: Vec<Request>,
    pub(super) notes: Vec<String>,
    /// What the loop said of the merge.
    pub(super) said: Vec<String>,
}

impl Attempt {
    pub(super) fn report(&self, route: &str) -> Value {
        assert_eq!(self.reports.len(), 1, "{}", self.log);
        assert!(self.reports[0].path.ends_with(route), "{}", self.log);
        self.reports[0].json()
    }

    /// What the clone's own `HEAD`, the agent's work, was submitted as.
    pub(super) fn submitted(&self) -> Value {
        let revision = self.revision();
        assert_eq!(revision["head"], sh(&self.tree, &["rev-parse", "HEAD"]));
        revision
    }

    pub(super) fn revision(&self) -> Value {
        let body = self.report("/result");
        assert_eq!(body["kind"], "submission");
        let revision = &body["revision"];
        assert_eq!(revision["pull"], "https://forge.example.invalid/o/r/pull/1");
        revision.clone()
    }
}

impl Scene {
    pub(super) fn new() -> Self {
        Self::of("source", ["from the origin\n", "reviewed\n", "upstream\n"])
    }

    /// A change to `file` that a reviewer accepted, and another on main since: the file before
    /// both, and as each left it.
    pub(super) fn of(file: &str, [before, reviewed, upstream]: [&str; 3]) -> Self {
        let rig = Rig::new();
        rig.configure(&[
            ("merge", "codex-exec", "model-a", "high"),
            ("build", "codex-exec", "model-a", "high"),
        ]);
        tool(&rig.path("bin"), "gh", &format!("{REST}{FORGE}"));
        let work = rig.path("work");
        commit(&work, &[(file, before)], "before both");
        sh(&work, &["checkout", "-qb", BRANCH]);
        fs::write(work.join(file), reviewed).unwrap();
        sh(&work, &["commit", "-qam", "reviewed change"]);
        sh(&work, &["push", "-q", "origin", BRANCH]);
        let accepted = sh(&work, &["rev-parse", "HEAD"]);
        sh(&work, &["checkout", "-q", "main"]);
        let main = commit(&work, &[(file, upstream)], "upstream change");
        Self {
            rig,
            accepted,
            main,
            view: None,
        }
    }

    pub(super) fn tip(&self) -> String {
        sh(&self.rig.path("origin.git"), &["rev-parse", BRANCH])
    }

    fn merge_sibling_into_main(&self) {
        let work = self.rig.path("work");
        sh(&work, &["checkout", "-qb", "sibling", "main^"]);
        sh(&work, &["commit", "-q", "--allow-empty", "-m", "sibling"]);
        sh(&work, &["checkout", "-q", "main"]);
        sh(&work, &["merge", "-q", "--no-edit", "sibling"]);
        sh(&work, &["push", "-q", "origin", "main"]);
    }

    fn attempt(
        &self,
        lane_name: &str,
        generation: u64,
        script: &str,
        env: &[(&str, &str)],
    ) -> Attempt {
        let rig = &self.rig;
        tool(
            &rig.path("bin"),
            "harness",
            &format!("touch \"$HOME/ran\"\n{script}"),
        );
        let service = rig.basic(vec![lane(lane_name, &["card-1"], 1, 0)]);
        let mut target = repositories::target("card-1", "o/r");
        target["base"] = if lane_name == "merge" {
            json!({"from":"accepted", "commit":self.accepted})
        } else {
            json!({"from":"preflight", "commit":self.main})
        };
        if env.contains(&("ADOPT", "yes")) {
            target["pull"] = json!(1);
        }
        let mut claim = repositories::reply("card-1", "work", Some(target), None);
        claim["generation"] = json!(generation);
        let root = rig.path(&format!("trees.noindex/{lane_name}"));
        let view = (self.view.clone()).unwrap_or_else(|| mergiraf::seen(Vec::new(), &[]));
        let merges = lane_name == "merge";
        let unread = env.contains(&("CARD", "unread"));
        let refuse = env.contains(&("REFUSE", "yes"));
        let no_base = env.contains(&("NO_BASE", "yes"));
        let card = no_base.then(|| repositories::filed(rig, "card-1", "o/r"));
        let api = StandIn::start(move |req, _| {
            if let Some(card) = &card {
                if req.path == "/v1/epochs/demo/cards/card-1" {
                    return (200, card.clone());
                }
                if req.path.ends_with("/claims") {
                    return match req.json().get("base") {
                        None => (409, problem("no_base", "need a client base")),
                        Some(base) => {
                            assert_eq!(*base, service.base);
                            (200, claim.to_string())
                        }
                    };
                }
            }
            if req.path.ends_with("/claims") {
                let body = req.json();
                assert!(body.get("base").is_none(), "{body}");
                assert!(!root.join(body["launch"].as_str().unwrap()).exists());
                return (200, claim.to_string());
            }
            if req.path.ends_with("/notes") {
                let receipt = json!({"kind": "noted", "card": "card-1"});
                let noted = json!({"repeated": false, "receipt": receipt, "opened": []});
                return (200, noted.to_string());
            }
            if refuse && req.path.ends_with("/result") {
                return (409, problem("claim_closed", "the claim is closed"));
            }
            if merges && !unread && req.path.ends_with("/cards/card-1") {
                return (200, view.to_string());
            }
            service.answer(req)
        });
        let mut command = rig.cmd(&api);
        command
            .env("ACCEPTED", &self.accepted)
            .envs(env.iter().copied());
        let runner = rig.run_with(command, if self.view.is_some() { "1" } else { "60" });
        let claims = calls(&api, "/claims", 1);
        let launch = claims[0].json()["launch"].as_str().unwrap().to_owned();
        let tree = rig.path(&format!("trees.noindex/{lane_name}/{launch}"));
        let log = rig.path(&format!("logs/{lane_name}/{launch}.log"));
        // The worker keeps the log locked through its last request, even on a
        // setup release. A killed worker drops the lock without reporting.
        until(|| match fs::File::open(&log).unwrap().try_lock() {
            Ok(()) => Some(()),
            Err(fs::TryLockError::WouldBlock) => None,
            Err(fs::TryLockError::Error(error)) => panic!("worker log: {error}"),
        });
        let line = log.with_extension("setup.merge");
        until(|| (!line.exists()).then_some(()));
        let (_, stderr) = text(&runner.stop());
        let said = run_lines(&stderr)
            .filter_map(|line| line.strip_prefix("cm run: merge: "))
            .map(|line| line.split(" lane=").next().unwrap())
            .map(str::to_owned)
            .collect();
        let log = fs::read_to_string(log).unwrap();
        assert_eq!(
            requests(&api, "/claims").len(),
            1 + usize::from(no_base),
            "{log}"
        );
        let (notes, reports): (Vec<_>, Vec<_>) = api
            .requests()
            .into_iter()
            .filter(|r| r.path.contains("/claims/"))
            .partition(|r| r.path.ends_with("/notes"));
        let notes = (notes.iter())
            .map(|r| r.json()["note"].as_str().unwrap().to_owned())
            .collect();
        Attempt {
            tree,
            log,
            reports,
            notes,
            said,
        }
    }

    pub(super) fn merge(&self, generation: u64, script: &str, env: &[(&str, &str)]) -> Attempt {
        self.attempt("merge", generation, script, env)
    }
}

#[test]
fn a_merge_that_needs_a_base_gets_it_as_any_other_claim_does() {
    let scene = Scene::new();
    let attempt = scene.merge(1, RESOLVE, &[("NO_BASE", "yes")]);
    assert_eq!(attempt.submitted()["head"], scene.tip());
}

#[test]
fn a_merge_worker_submits_a_fast_forward_of_the_existing_branch() {
    for (resolution, adopt) in [("resolved", "yes"), ("upstream", "no")] {
        let scene = Scene::new();
        let rig = &scene.rig;
        tool(
            &rig.path("home/hooks"),
            "pre-push",
            r#"test "$1" = origin && cat > "$HOME/hook.log""#,
        );
        tool(
            &rig.path("bin"),
            "git",
            r#"
PATH=${PATH#*:}
for arg do
    if [ "$arg" = push ]; then
        printf '%s\n' "$@" >> "$HOME/push.log"
        break
    fi
done
exec git "$@"
"#,
        );
        let script = format!("git config core.hooksPath \"$HOME/hooks\"\n{RESOLVE}");
        let attempt = scene.merge(1, &script, &[("RESOLUTION", resolution), ("ADOPT", adopt)]);
        let revision = attempt.submitted();
        let head = scene.tip();
        assert_eq!(revision["head"], head);
        assert_eq!(
            sh(&attempt.tree, &["show", "-s", "--format=%P", "HEAD"]),
            format!("{} {}", scene.accepted, scene.main)
        );
        assert_eq!(sh(&attempt.tree, &["show", "HEAD:source"]), resolution);
        assert!(attempt.tree.join(".git").is_dir());
        assert!(!attempt.tree.join(".git/objects/info/alternates").exists());
        let push = fs::read_to_string(rig.path("home/push.log")).unwrap();
        assert_eq!(
            fs::read_to_string(rig.path("home/hook.log")).unwrap(),
            format!("{head} {head} refs/heads/{BRANCH} {}\n", scene.accepted)
        );
        assert!(
            push.lines()
                .any(|line| line == format!("{head}:refs/heads/{BRANCH}")),
            "{push}"
        );
        assert!(
            !push.contains("--force") && !push.contains("\n-f\n") && !push.contains("\n+"),
            "{push}"
        );
        let patch = revision["patch"].as_str().unwrap();
        assert_eq!(patch.len(), 40);
        assert!(patch.bytes().all(|b| b.is_ascii_hexdigit()));
        if resolution == "upstream" {
            assert_eq!(patch, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        }
        assert!(
            !fs::read_to_string(rig.path("home/gh.log"))
                .unwrap()
                .contains("POST")
        );
    }
}

#[test]
fn a_merge_review_fix_continues_from_the_previous_resolution_in_a_fresh_clone() {
    let scene = Scene::new();
    // The merge worker's standard input is its packet alone.
    let first = scene.merge(1, &format!("cmp - .cm/packet.md || exit 1\n{RESOLVE}"), &[]);
    first.submitted();
    let merged = scene.tip();
    let fix = scene.merge(
        2,
        r#"
set -eu
cmp - .cm/packet.md
test "$(git rev-parse HEAD)" = "$PREVIOUS"
test "$(git rev-parse HEAD^1)" = "$ACCEPTED"
printf 'reworked resolution\n' > source
printf '{"summary":"Resolve the conflict"}' > .cm/result.json
"#,
        &[("PREVIOUS", &merged)],
    );
    fix.submitted();
    assert_ne!(first.tree, fix.tree);
    assert_eq!(sh(&fix.tree, &["rev-parse", "HEAD^"]), merged);
    let fixed = scene.tip();
    assert_ne!(merged, fixed);
    let next = scene.merge(3, REPORT_PUSHED, &[("PREVIOUS", &fixed)]);
    assert_eq!(next.submitted()["head"], fixed);
}

const REPORT_PUSHED: &str = r#"
set -eu
test "$(git rev-parse HEAD)" = "$PREVIOUS"
printf '{"summary":"Resolve the conflict"}' > .cm/result.json
"#;

#[test]
fn a_merge_pushed_by_someone_else_survives_a_later_main_commit() {
    let scene = Scene::new();
    let work = scene.rig.path("work");
    sh(&work, &["checkout", "-q", BRANCH]);
    sh(
        &work,
        &[
            "merge",
            "-q",
            "-s",
            "ours",
            "-m",
            "independent resolution",
            "main",
        ],
    );
    sh(&work, &["push", "-q", "origin", BRANCH]);
    let merged = scene.tip();
    sh(&work, &["checkout", "-q", "main"]);
    commit(&work, &[("other", "next\n")], "advance main");
    let attempt = scene.merge(1, REPORT_PUSHED, &[("PREVIOUS", &merged)]);
    assert_eq!(attempt.submitted()["head"], merged);
    assert_eq!(scene.tip(), merged);
}

#[test]
fn a_fresh_merge_claim_reports_the_pushed_merge_after_an_interruption() {
    for interruption in ["kill", "git", "forge"] {
        let scene = Scene::new();
        if interruption == "git" {
            tool(
                &scene.rig.path("bin"),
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
        }
        let first = scene.merge(1, RESOLVE, &[("INTERRUPT", interruption)]);
        if interruption == "kill" {
            assert!(first.reports.is_empty(), "{}", first.log);
        } else {
            let reason = if interruption == "git" {
                "lost push reply"
            } else {
                "lost forge reply"
            };
            assert!(
                first.report("/release")["reason"]
                    .as_str()
                    .unwrap()
                    .contains(reason),
                "{}",
                first.log
            );
        }
        let merged = scene.tip();
        assert_ne!(merged, scene.accepted);
        let second = scene.merge(2, REPORT_PUSHED, &[("PREVIOUS", &merged)]);
        assert_ne!(first.tree, second.tree);
        assert_eq!(second.submitted()["head"], merged);
        assert_eq!(scene.tip(), merged);
    }
}

#[test]
fn merge_and_build_never_inherit_each_others_local_work() {
    for (from, to) in [("build", "merge"), ("merge", "build"), ("merge", "merge")] {
        let scene = Scene::new();
        let old = scene.attempt(
            from,
            1,
            r#"
set -eu
echo committed > private
git add private
git commit -qm private
echo dirty > source
echo untracked > pending
exit 1
"#,
            &[],
        );
        old.report("/release");
        assert_ne!(sh(&old.tree, &["rev-parse", "HEAD"]), scene.accepted);
        assert!(old.tree.join("pending").exists());
        let fresh = scene.attempt(
            to,
            2,
            r#"
set -eu
test "$(git rev-parse HEAD)" = "$ACCEPTED"
test "$(cat source)" = reviewed
test ! -e private
test ! -e pending
printf '{"ask":"clean"}' > .cm/result.json
"#,
            &[],
        );
        assert_eq!(fresh.report("/asks")["reason"], "clean");
        assert_ne!(fresh.tree, old.tree);
        assert_eq!(
            fs::read_to_string(old.tree.join("source")).unwrap(),
            "dirty\n"
        );
    }
}

#[test]
fn merge_attempts_in_a_shared_root_do_not_make_build_recovery_ambiguous() {
    let scene = Scene::new();
    let rig = &scene.rig;
    let build = scene.attempt("build", 1, "echo kept > pending; exit 1", &[]);
    build.report("/release");
    let merge = scene.merge(1, "echo ignored > pending; exit 1", &[]);
    merge.report("/release");
    // A shared worktrees root contains both launch folders for this generation.
    fs::rename(
        &merge.tree,
        rig.path("trees.noindex/build")
            .join(merge.tree.file_name().unwrap()),
    )
    .unwrap();
    let retry = scene.attempt(
        "build",
        2,
        r#"
set -eu
test "$(cat pending)" = kept
grep -F 'Start from the findings.' >/dev/null
printf '{"ask":"recovered"}' > .cm/result.json
"#,
        &[],
    );
    assert_eq!(retry.report("/asks")["reason"], "recovered");
}

#[test]
fn a_build_retry_keeps_work_when_a_new_lane_has_no_folder() {
    let scene = Scene::new();
    let first = scene.attempt("build", 1, "echo kept > pending; exit 1", &[]);
    first.report("/release");

    scene.rig.lane_table(
        &["merge", "build", "new"].map(|lane| (lane, "codex-exec", "model-a", "high")),
        &[],
    );
    assert!(!scene.rig.path("trees.noindex/new").exists());
    let retry = scene.attempt(
        "build",
        2,
        r#"printf '{"ask":"%s"}' "$(cat pending)" > .cm/result.json"#,
        &[],
    );
    assert_eq!(retry.report("/asks")["reason"], "kept");
}

#[test]
fn a_merge_worker_does_not_start_when_the_accepted_branch_moved() {
    let scene = Scene::new();
    let work = scene.rig.path("work");
    sh(&work, &["checkout", "-q", BRANCH]);
    sh(
        &work,
        &["commit", "-q", "--allow-empty", "-m", "advance the branch"],
    );
    sh(&work, &["push", "-q", "origin", BRANCH]);
    let moved = scene.tip();
    let attempt = scene.merge(1, RESOLVE, &[]);
    assert!(!scene.rig.path("home/ran").exists());
    assert_eq!(scene.tip(), moved);
    let report = attempt.report("/release");
    assert_eq!(report["setup"], true);
    let reason = report["reason"].as_str().unwrap();
    assert!(
        reason.contains(&moved) && reason.contains(&scene.accepted),
        "{reason}"
    );
}

#[test]
fn a_sibling_merged_into_main_cannot_start_a_merge_retry() {
    let scene = Scene::new();
    scene.merge_sibling_into_main();
    let work = scene.rig.path("work");
    sh(&work, &["checkout", "-q", BRANCH]);
    sh(&work, &["merge", "-q", "--no-edit", "main^2"]);
    sh(&work, &["push", "-q", "origin", BRANCH]);
    let moved = scene.tip();
    let attempt = scene.merge(2, REPORT_PUSHED, &[("PREVIOUS", &moved)]);
    assert!(!scene.rig.path("home/ran").exists(), "{}", attempt.log);
    assert_eq!(attempt.report("/release")["setup"], true);
    assert_eq!(scene.tip(), moved);
}

#[test]
fn a_sibling_merged_into_main_cannot_be_submitted_as_main() {
    let scene = Scene::new();
    scene.merge_sibling_into_main();
    let attempt = scene.merge(
        1,
        r#"
set -eu
git merge -q --no-edit origin/main^2
printf '{"summary":"Resolve the conflict"}' > .cm/result.json
"#,
        &[],
    );
    let report = attempt.report("/release");
    assert!(
        report["reason"]
            .as_str()
            .unwrap()
            .contains("must merge main")
    );
    assert_eq!(scene.tip(), scene.accepted);
    assert!(!scene.rig.path("home/gh.log").exists());
}

#[test]
fn a_merge_worker_rejects_a_non_merge_or_the_wrong_first_parent() {
    for script in [
        "git commit -q --allow-empty -m 'ordinary commit'",
        r#"git reset --hard "$(git commit-tree HEAD^{tree} -p HEAD -p HEAD^ -m 'already in the accepted head')""#,
        "git reset --hard origin/main; git merge -q -s ours -m 'reversed merge' \"$ACCEPTED\"",
        "git checkout -qb other origin/main; git commit -q --allow-empty -m 'not on main'; git checkout -q card/demo/card-1; git merge -q -s ours -m 'merged another branch' other",
    ] {
        let scene = Scene::new();
        let script = format!(
            "set -eu\n{script}\nprintf '{{\"summary\":\"Resolve the conflict\"}}' > .cm/result.json"
        );
        let attempt = scene.merge(1, &script, &[]);
        let report = attempt.report("/release");
        let reason = report["reason"].as_str().unwrap();
        assert!(
            reason.contains("accepted head as its first parent"),
            "{reason}"
        );
        assert_eq!(scene.tip(), scene.accepted);
        assert!(!scene.rig.path("home/gh.log").exists());
    }
}

#[test]
fn a_merge_worker_cannot_overwrite_a_branch_that_moves_during_work() {
    for (advance, can_fast_forward) in [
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
        let scene = Scene::new();
        let script = format!(
            "{RESOLVE}\n{advance}\ngit push -q origin \"$moved:refs/heads/{BRANCH}\"\nprintf '%s' \"$moved\" > .cm/moved"
        );
        let attempt = scene.merge(1, &script, &[]);
        let moved = fs::read_to_string(attempt.tree.join(".cm/moved")).unwrap();
        assert_eq!(scene.tip(), moved);
        let report = attempt.report("/release");
        let reason = report["reason"].as_str().unwrap();
        if can_fast_forward {
            assert!(
                reason.contains("during the merge claim")
                    && reason.contains(&scene.accepted)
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
        let scene = Scene::new();
        tool(
            &scene.rig.path("bin"),
            "git",
            r#"
set -eu
PATH=${PATH#*:}
for arg do
    if [ "$arg" = push ]; then
        moved=$(git -C "$2" rev-parse "$POSITION")
        git -C "$2" push -q origin "$moved:refs/heads/card/demo/card-1"
        printf '%s' "$moved" > "$2/.cm/moved"
        break
    fi
done
exec git "$@"
"#,
        );
        let script = format!("{RESOLVE}\ngit commit -q --allow-empty -m 'worker follow-up'");
        let attempt = scene.merge(1, &script, &[("POSITION", position)]);
        let moved = fs::read_to_string(attempt.tree.join(".cm/moved")).unwrap();
        assert_eq!(scene.tip(), moved);
        let report = attempt.report("/release");
        let reason = report["reason"].as_str().unwrap();
        assert!(
            reason.contains("during the merge claim")
                && reason.contains(&scene.accepted)
                && reason.contains(&moved),
            "{reason}"
        );
    }
}

#[test]
fn a_merge_worker_requires_an_open_pull_before_pushing() {
    for (adopt, state, why) in [
        ("yes", "CLOSED", "the card adopts is CLOSED"),
        ("no", "CLOSED", "was closed without a merge"),
        ("no", "MISSING", "has no open pull request"),
    ] {
        let scene = Scene::new();
        let attempt = scene.merge(1, RESOLVE, &[("ADOPT", adopt), ("PULL_STATE", state)]);
        assert_ne!(sh(&attempt.tree, &["rev-parse", "HEAD"]), scene.accepted);
        assert_eq!(scene.tip(), scene.accepted);
        let report = attempt.report("/release");
        let reason = report["reason"].as_str().unwrap();
        assert!(reason.contains(why), "{reason}");
        let calls = fs::read_to_string(scene.rig.path("home/gh.log")).unwrap();
        assert_eq!(calls.lines().count(), 1, "{calls}");
        assert!(calls.starts_with(if adopt == "yes" {
            "api repos/o/r/pulls/1 "
        } else {
            "api repos/o/r/pulls "
        }));
    }
}

#[test]
fn a_merge_worker_cannot_push_to_a_different_repository_from_origin() {
    let scene = Scene::new();
    sh(
        scene.rig.dir.path(),
        &["clone", "-q", "--bare", "origin.git", "other.git"],
    );
    let other = scene.rig.path("other.git");
    let script = format!("{RESOLVE}\ngit remote set-url --push origin \"$HOME/../other.git\"");
    let attempt = scene.merge(1, &script, &[]);
    let report = attempt.report("/release");
    let reason = report["reason"].as_str().unwrap();
    assert!(reason.contains("give origin one URL"), "{reason}");
    assert_eq!(sh(&other, &["rev-parse", BRANCH]), scene.accepted);
    assert!(!scene.rig.path("home/gh.log").exists());
}
