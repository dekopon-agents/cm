//! cm's own try at a merge claim's conflict, with a stand-in for Mergiraf, before the agent.
use super::merge::{Attempt, BRANCH, FORGE, Scene};
use super::*;

const BEFORE: &str = "fn first() {}\n";
const OURS: &str = "fn first() {}\nfn ours() {}\n";
const THEIRS: &str = "fn first() {}\nfn theirs() {}\n";

/// Keeps both sides' new lines, and leaves a conflict where a side changed one of the base's.
const MERGIRAF: &str = r#"
case "$1" in
--version) echo 'mergiraf 0.20.0' ;;
languages) test "$2" = --gitattributes; echo '*.rs merge=mergiraf' ;;
merge)
    echo "$*" >> "$HOME/mergiraf.log"
    if diff "$3" "$4" | grep -q '^<' || diff "$3" "$5" | grep -q '^<'; then
        git merge-file "$4" "$3" "$5"
        exit 1
    fi
    git merge-file --union "$4" "$3" "$5" ;;
esac
"#;

/// The first read of the checks shows none, the next one running, and those after `$CHECKS`.
const CHECKS: &str = r#"
case "$*" in
"api graphql "*)
    head=$(git ls-remote origin refs/heads/card/demo/card-1 | cut -f1)
    printf '{"data":{"viewer":{"login":"bot"},"repository":{"pullRequest":{"id":"P","state":"OPEN","mergeable":"%s","baseRefName":"main","headRefOid":"%s","isMergeQueueEnabled":true,"mergeCommit":null,"mergeQueueEntry":null,"timelineItems":{"nodes":[]}}}}}' "${MERGEABLE:-MERGEABLE}" "$head"
    exit 0 ;;
"api repos/o/r/rules/branches/main --paginate --slurp")
    echo '[[{"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"test"}]}}]]'
    exit 0 ;;
"run list -R o/r "*) echo "${RUNS:-[]}"; exit 0 ;;
"pr checks 1 -R o/r --required "*)
    echo read >> "$HOME/reads"
    if [ "${ON_CHECKS:-}" ]; then eval "$ON_CHECKS"; fi
    case $(wc -l < "$HOME/reads" | tr -d ' ') in
    1) echo 'no checks reported on the branch' >&2; exit 1 ;;
    2) echo '[{"name":"test","state":"IN_PROGRESS","bucket":"pending","link":""}]'; exit 8 ;;
    esac
    if [ "$CHECKS" = none ]; then echo 'no checks reported on the branch' >&2; exit 1; fi
    echo "$CHECKS"
    exit 0 ;;
"pr edit "*) printf '%s\n' "$*" > "$HOME/edited"; exit 0 ;;
esac
"#;

const PASSED: &str = r#"[{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]"#;
const FAILED: &str = r#"[{"name":"test","state":"FAILURE","bucket":"fail","link":"https://forge.example.invalid/o/r/actions/runs/5/job/6"}]"#;
const RUNNING: &str = r#"[{"name":"test","state":"IN_PROGRESS","bucket":"pending","link":""}]"#;

/// The agent: it starts from the accepted head with nothing of a try, and keeps both changes.
const AGENT: &str = r#"
set -eu
cat > "$HOME/told"
test "$(git branch --show-current)" = card/demo/card-1
test "$(git rev-parse HEAD)" = "$ACCEPTED"
test -z "$(git status --porcelain --ignored --untracked-files=all | grep -v ' .cm/')"
if git merge -q --no-ff -m 'Merge main into this branch' origin/main; then exit 2; fi
printf 'fn agent() {}\n' > lib.rs
git add lib.rs
git commit -qm 'Merge main into this branch'
printf '{"summary":"Resolve the conflict"}' > .cm/result.json
"#;

fn verdict(seq: u64, gate: &str, word: &str, text: &str) -> Value {
    json!({"seq": seq, "at": seq, "actor": "t", "verb": "verdict",
        "event": {"verb": "verdict", "card": format!("card-1~{gate}~1"), "generation": 1,
            "verdict": word, "findings": [{"row": "new", "text": text}]}})
}

fn submission(seq: u64, head: &str) -> Value {
    json!({"seq": seq, "at": seq, "actor": "t", "verb": "submit",
        "event": {"verb": "submit", "card": "card-1", "generation": 1, "adopts": [],
            "revision": {"kind": "pull", "head": head, "patch": "0".repeat(40),
                "pull": "https://forge.example.invalid/o/r/pull/1"}}})
}

fn conflict() -> Vec<Value> {
    vec![
        verdict(3, "review", "fix", "a finding"),
        verdict(5, "ship", "conflict", "conflicts with the base"),
    ]
}

/// The card with `history`, and claim notes an earlier claim left.
fn seen(history: Vec<Value>, notes: &[String]) -> Option<Value> {
    let role = json!({"kind": "work", "commits": [], "moves": 0, "pin": 1, "relies_on": [],
        "file": {"reference": "cmrn:demo:card/card-1@0", "hash": "00"}});
    let mut view = repositories::card_view("card-1", "merge", "work", role);
    view["history"] = json!(history);
    view["detail"]["notes"] = notes
        .iter()
        .map(|note| json!({"generation": 1, "note": note}))
        .collect();
    Some(view)
}

fn scene(reviewed: &str, upstream: &str) -> Scene {
    let mut scene = Scene::of("lib.rs", [BEFORE, reviewed, upstream]);
    let bin = scene.rig.path("bin");
    tool(&bin, "mergiraf", MERGIRAF);
    tool(&bin, "gh", &format!("{CHECKS}\n{FORGE}"));
    scene.view = seen(conflict(), &[]);
    let out = Command::new("git")
        .current_dir(scene.rig.path("work"))
        .args(["merge-tree", "--write-tree", BRANCH, "main"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "Git alone conflicts");
    scene
}

fn home(scene: &Scene, name: &str) -> Option<String> {
    fs::read_to_string(scene.rig.path("home").join(name)).ok()
}

fn merge(scene: &Scene, generation: u64, script: &str, env: &[(&str, &str)]) -> Attempt {
    let mut all = vec![("CM_SHIP_MINUTE_MS", "20"), ("CHECKS", PASSED)];
    all.extend_from_slice(env);
    scene.merge(generation, script, &all)
}

fn show(scene: &Scene, what: &str) -> String {
    let origin = scene.rig.path("origin.git");
    sh(&origin, &["show", "-s", "--format=%P", what])
}

/// The one line of the loop's log, which the card's history holds as well.
fn told_apart<'a>(attempt: &'a Attempt, how: &str) -> &'a str {
    let [said] = attempt.said.as_slice() else {
        panic!("{:?}\n{}", attempt.said, attempt.log);
    };
    let said = said.strip_prefix("card-1 ").unwrap();
    assert!(said.starts_with(how), "{said}");
    assert_eq!(attempt.notes.last().unwrap(), said);
    said
}

#[test]
fn cm_merges_two_functions_at_one_place_without_an_agent_even_while_main_moves() {
    for moves in [false, true] {
        let scene = scene(OURS, THEIRS);
        let work = scene.rig.path("work");
        sh(&work, &["checkout", "-qb", "next"]);
        fs::write(work.join("lib.rs"), "fn rewritten() {}\n").unwrap();
        sh(&work, &["commit", "-qam", "rewrite"]);
        let on_checks = r#"git -C "$HOME/../work" push -q origin next:main"#;
        let mut env = vec![];
        if moves {
            env = vec![
                ("ON_CHECKS", on_checks),
                ("MERGEABLE", "CONFLICTING"),
                ("RUNS", RUN),
            ];
        }
        let attempt = merge(&scene, 1, "exit 1", &env);
        let head = attempt.submitted()["head"].as_str().unwrap().to_owned();
        assert_eq!(home(&scene, "ran"), None, "no agent starts");
        assert_eq!(scene.tip(), head);
        assert_eq!(
            show(&scene, &head),
            format!("{} {}", scene.accepted, scene.main)
        );
        let merged = sh(&attempt.tree, &["show", "HEAD:lib.rs"]);
        assert_eq!(merged, "fn first() {}\nfn ours() {}\nfn theirs() {}");
        let message = sh(&attempt.tree, &["show", "-s", "--format=%B", "HEAD"]);
        assert_eq!(message, "Merge main into this branch");
        let config = sh(&attempt.tree, &["config", "--list", "--show-origin"]);
        assert!(!config.contains("mergiraf"), "{config}");
        assert!(
            home(&scene, "reads").unwrap().lines().count() >= 3,
            "it waited"
        );
        // The pull request keeps its own title and body.
        let edited = home(&scene, "edited").unwrap();
        for part in [
            "--title Resolve the conflict --body Resolve the conflict\n\n## Merge with main\n",
            "with mergiraf 0.20.0; Git alone conflicts in lib.rs",
        ] {
            assert!(edited.contains(part), "{edited}");
        }
        let [pushing, _] = attempt.notes.as_slice() else {
            panic!("{:?}", attempt.notes);
        };
        assert!(
            pushing.starts_with(&format!("pushing cm's merge {head}: ")),
            "{pushing}"
        );
        let said = told_apart(&attempt, &format!("merged by cm as {head}, with no agent"));
        assert!(
            said.contains("mergiraf 0.20.0; Git alone conflicts in lib.rs"),
            "{said}"
        );
    }
}

const RUN: &str =
    r#"[{"databaseId":5,"workflowName":"CI","status":"in_progress","conclusion":""}]"#;

#[test]
fn a_conflict_mergiraf_leaves_goes_to_an_agent_with_nothing_of_the_try() {
    let scene = scene("fn mine() {}\n", "fn yours() {}\n");
    let attempt = merge(&scene, 1, AGENT, &[]);
    let head = attempt.submitted()["head"].as_str().unwrap().to_owned();
    assert_eq!(
        show(&scene, &head),
        format!("{} {}", scene.accepted, scene.main)
    );
    assert_eq!(home(&scene, "reads"), None, "cm pushed nothing to check");
    let why = "mergiraf 0.20.0 merged no file and left a conflict in lib.rs";
    told_apart(&attempt, &format!("goes to an agent: {why}"));
    let told = home(&scene, "told").unwrap();
    assert!(told.starts_with("work\n") && told.contains(why), "{told}");
}

/// A clean merge that does not pass its checks. The agent's own is the first commit after the
/// accepted head on what it submits, and cm's is behind it.
#[test]
fn a_merge_whose_checks_do_not_pass_goes_to_an_agent_in_the_same_claim() {
    for (env, why) in [
        (
            vec![("CHECKS", FAILED)],
            "required checks failed: test FAILURE at https://forge.example.invalid/o/r/actions/runs/5/job/6",
        ),
        (
            vec![("CHECKS", RUNNING), ("CM_SHIP_MINUTE_MS", "5")],
            "its required checks did not finish: waiting for test",
        ),
        (
            vec![("CHECKS", "none"), ("MERGEABLE", "CONFLICTING")],
            "it conflicts with main again, so no check can run",
        ),
    ] {
        let scene = scene(OURS, THEIRS);
        let attempt = merge(&scene, 1, AGENT, &env);
        let own = pushed(&attempt);
        submits_over(&scene, &attempt, &own);
        let said = told_apart(&attempt, &format!("goes to an agent: cm's merge {own} of "));
        assert!(said.ends_with(why), "{said}");
        let told = home(&scene, "told").unwrap();
        assert!(told.contains(why) && told.contains(&own), "{told}");
    }
}

/// The merge the attempt's first note names.
fn pushed(attempt: &Attempt) -> String {
    let own = attempt.notes[0]
        .strip_prefix("pushing cm's merge ")
        .unwrap();
    own.split(':').next().unwrap().to_owned()
}

/// The attempt submitted its agent's merge of the accepted head and main, with `own` behind it.
fn submits_over(scene: &Scene, attempt: &Attempt, own: &str) {
    let head = attempt.submitted()["head"].as_str().unwrap().to_owned();
    assert_eq!(scene.tip(), head);
    let parents = show(scene, &head);
    let (agents, behind) = parents.split_once(' ').unwrap();
    assert_eq!(behind, own);
    assert_eq!(
        show(scene, agents),
        format!("{} {}", scene.accepted, scene.main)
    );
    assert_eq!(sh(&attempt.tree, &["show", "HEAD:lib.rs"]), "fn agent() {}");
}

#[test]
fn a_claim_after_an_unproved_merge_of_cms_starts_its_agent_from_the_accepted_head() {
    let mut scene = scene(OURS, THEIRS);
    let first = merge(
        &scene,
        1,
        "exit 1",
        &[("ON_CHECKS", r#"kill -KILL "$PPID""#)],
    );
    assert!(first.reports.is_empty(), "{}", first.log);
    let own = pushed(&first);
    assert_eq!(scene.tip(), own);
    let unproved = scene.view.clone();
    scene.view = seen(conflict(), &first.notes);
    let second = merge(&scene, 2, AGENT, &[]);
    submits_over(&scene, &second, &own);
    told_apart(
        &second,
        &format!("goes to an agent: an earlier claim left cm's own merge {own}"),
    );
    // An agent's merge, which no note names, is where the next claim goes on from.
    let tip = scene.tip();
    let goes_on = r#"
test "$(git rev-parse HEAD)" = "$PREVIOUS"
printf '{"summary":"Resolve the conflict"}' > .cm/result.json
"#;
    scene.view = unproved;
    let third = merge(&scene, 3, goes_on, &[("PREVIOUS", &tip)]);
    assert_eq!(third.submitted()["head"], tip);
}

#[test]
fn a_review_fix_of_cms_submitted_merge_goes_on_from_it() {
    let mut scene = scene(OURS, THEIRS);
    let first = merge(&scene, 1, "exit 1", &[]);
    let own = first.submitted()["head"].as_str().unwrap().to_owned();
    let mut history = conflict();
    history.push(submission(6, &own));
    history.push(verdict(7, "review", "fix", "a finding"));
    scene.view = seen(history, &first.notes);
    let script = r#"
set -eu
test "$(git rev-parse HEAD)" = "$PREVIOUS"
echo 'fn fixed() {}' >> lib.rs
printf '{"summary":"Resolve the conflict"}' > .cm/result.json
"#;
    let second = merge(&scene, 2, script, &[("PREVIOUS", &own)]);
    let head = second.submitted()["head"].as_str().unwrap().to_owned();
    assert_eq!(show(&scene, &head), own);
}

#[test]
fn only_a_conflict_is_tried() {
    let broken = "the merge with the base fails checks: test";
    let mut scene = scene(OURS, THEIRS);
    let mut history = conflict();
    history.push(verdict(9, "ship", "conflict", broken));
    scene.view = seen(history, &[]);
    let attempt = merge(&scene, 1, AGENT, &[]);
    attempt.submitted();
    assert_eq!(home(&scene, "mergiraf.log"), None);
    assert_eq!(home(&scene, "told").unwrap(), "work\n");
    assert!(
        attempt.said.is_empty() && attempt.notes.is_empty(),
        "{:?}",
        attempt.notes
    );
}

#[test]
fn without_mergiraf_the_agent_starts_as_before() {
    let scene = scene(OURS, THEIRS);
    let bin = scene.rig.path("bin");
    fs::remove_file(bin.join("mergiraf")).unwrap();
    // This machine's own Mergiraf is beside its Git.
    let real = Command::new("which").arg("git").output().unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    tool(&bin, "git", &format!("exec '{}' \"$@\"", real.trim()));
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let attempt = merge(&scene, 1, AGENT, &[("PATH", &path)]);
    attempt.submitted();
    assert_eq!(home(&scene, "told").unwrap(), "work\n");
    assert!(attempt.notes.is_empty(), "{:?}", attempt.notes);
    let [said] = attempt.said.as_slice() else {
        panic!("{:?}\n{}", attempt.said, attempt.log);
    };
    assert!(
        said.starts_with("card-1 goes to an agent: cm cannot run mergiraf: "),
        "{said}"
    );
}

#[test]
fn a_card_cancelled_while_its_checks_run_starts_no_agent_and_reports_nothing() {
    let scene = scene(OURS, THEIRS);
    let cancel =
        r#"for log in "$HOME"/../logs/merge/*.log; do touch "${log%.log}.setup.cancelled"; done"#;
    let attempt = merge(&scene, 1, AGENT, &[("ON_CHECKS", cancel)]);
    assert!(attempt.reports.is_empty(), "{}", attempt.log);
    assert_eq!(home(&scene, "ran"), None);
    assert!(attempt.said.is_empty(), "{:?}", attempt.said);
}
