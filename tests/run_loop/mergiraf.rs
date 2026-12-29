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
    if [ "${STALE:-}" ] && ! [ -e "$HOME/reads" ]; then MERGEABLE=CONFLICTING; fi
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
esac
case $call in
list|read) if [ "${UNREAD:-}" ] && ! [ -e "$HOME/told" ]; then echo 'not logged in' >&2; exit 1; fi ;;
edit) cp "$0.edit" "$HOME/edited"; pull "$number" 0 OPEN; exit 0 ;;
esac
"#;

const PASSED: &str = r#"[{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]"#;
const FAILED: &str = r#"[{"name":"test","state":"FAILURE","bucket":"fail","link":"https://forge.example.invalid/o/r/actions/runs/5/job/6"}]"#;
/// Two required jobs of one name, of which one has passed.
const TWINS: &str = r#"[{"name":"test","state":"IN_PROGRESS","bucket":"pending","link":""},{"name":"test","state":"SUCCESS","bucket":"pass","link":""}]"#;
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
pub(super) fn seen(history: Vec<Value>, notes: &[String]) -> Value {
    let role = json!({"kind": "work", "commits": [], "moves": 0, "pin": 1, "relies_on": [],
        "file": {"reference": "cmrn:demo:card/card-1@0", "hash": "00"}});
    let mut view = repositories::card_view("card-1", "merge", "work", role);
    view["history"] = json!(history);
    view["detail"]["notes"] = notes
        .iter()
        .map(|note| json!({"generation": 1, "note": note}))
        .collect();
    view
}

fn scene(reviewed: &str, upstream: &str) -> Scene {
    let mut scene = Scene::of("lib.rs", [BEFORE, reviewed, upstream]);
    let bin = scene.rig.path("bin");
    tool(&bin, "mergiraf", MERGIRAF);
    tool(&bin, "rustfmt", "cat");
    tool(&bin, "gh", &format!("{REST}{CHECKS}\n{FORGE}"));
    scene.view = Some(seen(conflict(), &[]));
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
fn cm_merges_a_conflict_reported_by_a_check_without_an_agent() {
    let mut scene = scene(OURS, THEIRS);
    let rig = &scene.rig;
    token(&rig.path("tokens"), "demo", "work", Some("ship"));
    ship::checkout_origin(rig, "o/r.git");
    let card = "card-1~check~1";
    let state = rig.basic(vec![lane("ship", &[card], 1, 0)]);
    let (_, reply) = ship::ship_claim(card, "check", "o/r", &scene.accepted);
    let mut claim: Value = serde_json::from_str(&reply).unwrap();
    claim["card_kind"] = json!("check");
    claim["judges"]["pull"] = json!("https://forge.example.invalid/o/r/pull/1");
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            return (200, claim.to_string());
        }
        if req.path.ends_with(card) {
            return ship::gate(card);
        }
        if req.path.ends_with("/result") {
            let judged = json!({"kind":"judged", "card":card, "verdict":req.json()["verdict"]});
            return (
                200,
                json!({"repeated":false,"receipt":judged,"opened":[]}).to_string(),
            );
        }
        state.answer(req)
    });
    let out = rig
        .cmd(&api)
        .env("MERGEABLE", "CONFLICTING")
        .args(["run", "--once", "--worktree", "work"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let report = requests(&api, "/result")[0].json();
    let event = verdict(
        2,
        "check",
        report["verdict"].as_str().unwrap(),
        report["findings"][0]["text"].as_str().unwrap(),
    );
    scene.view = Some(seen(vec![submission(1, &scene.accepted), event], &[]));

    let attempt = merge(&scene, 1, "exit 1", &[]);
    assert_eq!(home(&scene, "ran"), None, "{report}");
    assert_eq!(attempt.revision()["head"], scene.tip());
    assert_eq!(
        show(&scene, &scene.tip()),
        format!("{} {}", scene.accepted, scene.main)
    );
    told_apart(&attempt, "merged by cm");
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
        // GitHub can still show the old conflict on the first read after the push.
        let mut env = vec![("STALE", "yes")];
        if moves {
            env = vec![
                ("ON_CHECKS", on_checks),
                ("MERGEABLE", "CONFLICTING"),
                ("RUNS", RUN),
            ];
        }
        let attempt = merge(&scene, 1, "exit 1", &env);
        let head = attempt.revision()["head"].as_str().unwrap().to_owned();
        assert_eq!(home(&scene, "ran"), None, "no agent starts");
        assert_eq!(scene.tip(), head);
        assert_eq!(
            show(&scene, &head),
            format!("{} {}", scene.accepted, scene.main)
        );
        let origin = scene.rig.path("origin.git");
        let merged = sh(&origin, &["show", &format!("{head}:lib.rs")]);
        assert_eq!(merged, "fn first() {}\nfn ours() {}\nfn theirs() {}");
        let message = sh(&origin, &["show", "-s", "--format=%B", &head]);
        assert_eq!(message, "Merge main into this branch");
        let config = sh(&attempt.tree, &["config", "--list", "--show-origin"]);
        assert!(!config.contains("mergiraf"), "{config}");
        assert!(
            home(&scene, "reads").unwrap().lines().count() >= 3,
            "it waited"
        );
        // The pull request keeps its own title and body.
        let edited = home(&scene, "edited").unwrap();
        let edited: Value = serde_json::from_str(&edited).unwrap();
        assert_eq!(edited["title"], "Resolve the conflict");
        let body = edited["body"].as_str().unwrap();
        for part in [
            "Resolve the conflict\n\n## Merge with main\n",
            "with mergiraf 0.20.0; Git alone conflicts in lib.rs",
        ] {
            assert!(body.contains(part), "{body}");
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
fn rustfmt_formats_only_the_conflicted_rust_in_the_merge() {
    let mut scene = scene(OURS, "fn first() {}\nasync fn added(){work();}\n");
    let work = scene.rig.path("work");
    sh(&work, &["checkout", "-q", BRANCH]);
    fs::write(work.join("other.txt"), "ours\n").unwrap();
    sh(&work, &["add", "--all"]);
    sh(&work, &["commit", "-qm", "another conflict"]);
    sh(&work, &["push", "-q", "origin", BRANCH]);
    scene.accepted = sh(&work, &["rev-parse", "HEAD"]);
    sh(&work, &["checkout", "-q", "main"]);
    scene.main = commit(
        &work,
        &[
            (
                "Cargo.toml",
                "[package]\nedition.workspace = true\n[workspace.package]\nedition = \"2024\"\n",
            ),
            ("rustfmt.toml", "hard_tabs = true\n"),
            (
                "rust-toolchain.toml",
                include_str!("../../rust-toolchain.toml"),
            ),
            ("untouched.rs", "fn untouched(){}\n"),
            ("other.txt", "theirs\n"),
        ],
        "configure formatting on main",
    );
    let bin = scene.rig.path("bin");
    tool(&bin, "mergiraf", &MERGIRAF.replace("*.rs", "*"));
    fs::remove_file(bin.join("rustfmt")).unwrap();
    let attempt = merge(&scene, 1, "exit 1", &[("RUSTUP_TOOLCHAIN", "wrong")]);
    let head = pushed(&attempt);
    assert_eq!(attempt.revision()["head"], head);
    assert!(
        attempt.notes[0].ends_with("rustfmt formatted lib.rs"),
        "{:?}",
        attempt.notes
    );
    assert_eq!(
        show(&scene, &head),
        format!("{} {}", scene.accepted, scene.main)
    );
    let origin = scene.rig.path("origin.git");
    let read = |file| sh(&origin, &["show", &format!("{head}:{file}")]);
    assert_eq!(
        read("lib.rs"),
        format!("{OURS}async fn added() {{\n\twork();\n}}")
    );
    assert_eq!(read("untouched.rs"), "fn untouched(){}");
    assert_eq!(read("other.txt"), "ours\ntheirs");
    assert_eq!(sh(&attempt.tree, &["rev-parse", "HEAD"]), scene.accepted);
    assert_eq!(sh(&attempt.tree, &["status", "--porcelain"]), "");
}

#[test]
fn rustfmt_never_follows_configuration_links_or_quotes_manifest_source() {
    for name in [
        "Cargo.toml",
        "rustfmt.toml",
        "rust-toolchain.toml",
        "invalid",
    ] {
        let mut scene = scene(OURS, THEIRS);
        let work = scene.rig.path("work");
        sh(&work, &["checkout", "-q", BRANCH]);
        let marker = "harmless-marker";
        let reason = if name == "invalid" {
            fs::write(work.join("Cargo.toml"), marker).unwrap();
            "invalid TOML"
        } else {
            let outside = scene.rig.path("outside");
            fs::write(&outside, marker).unwrap();
            std::os::unix::fs::symlink(outside, work.join(name)).unwrap();
            name
        };
        sh(&work, &["add", "--all"]);
        sh(&work, &["commit", "-qm", "unusable configuration"]);
        sh(&work, &["push", "-q", "origin", BRANCH]);
        scene.accepted = sh(&work, &["rev-parse", "HEAD"]);
        sh(&work, &["checkout", "-q", "main"]);
        tool(&scene.rig.path("bin"), "rustfmt", "echo unexpected");
        let attempt = merge(&scene, 1, "exit 1", &[]);
        assert_eq!(attempt.revision()["head"], scene.tip());
        let note = &attempt.notes[0];
        assert!(!note.contains(marker), "{note}");
        assert!(
            note.contains("kept Mergiraf's lib.rs") && note.contains(reason),
            "{note}"
        );
        assert_eq!(
            sh(
                &scene.rig.path("origin.git"),
                &["show", &format!("{BRANCH}:lib.rs")]
            ),
            format!("{OURS}fn theirs() {{}}")
        );
    }
}

/// Give the scripts just their tools, even where /usr/bin supplies rustfmt or Mergiraf.
fn system_path(scene: &Scene) -> String {
    let bin = scene.rig.path("bin");
    let tools = Command::new("which")
        .args([
            "git", "cat", "cp", "cut", "diff", "grep", "touch", "tr", "wc", "sh",
        ])
        .output()
        .unwrap();
    assert!(tools.status.success());
    for path in String::from_utf8(tools.stdout).unwrap().lines() {
        std::os::unix::fs::symlink(path, bin.join(Path::new(path).file_name().unwrap())).unwrap();
    }
    bin.display().to_string()
}

#[test]
fn rustfmt_leaves_a_formatted_tree_alone_and_falls_back_on_failure() {
    for (formatter, outcome) in [
        (Some("cat"), "rustfmt left lib.rs unchanged"),
        (
            Some(
                "echo partial; printf 'info: syncing\\nerror: parse error\\n1 | excerpt\\n' >&2; exit 1",
            ),
            "parse error",
        ),
        (None, "could not start"),
    ] {
        let scene = scene(OURS, THEIRS);
        let bin = scene.rig.path("bin");
        if let Some(script) = formatter {
            tool(&bin, "rustfmt", script);
        } else {
            fs::remove_file(bin.join("rustfmt")).unwrap();
        }
        let path = system_path(&scene);
        let attempt = merge(&scene, 1, "exit 1", &[("PATH", &path)]);
        assert_eq!(attempt.revision()["head"], scene.tip());
        let work = scene.rig.path("work");
        fs::write(work.join("lib.rs"), format!("{OURS}fn theirs() {{}}\n")).unwrap();
        sh(&work, &["add", "lib.rs"]);
        let tree = sh(
            &scene.rig.path("origin.git"),
            &["rev-parse", &format!("{BRANCH}^{{tree}}")],
        );
        assert_eq!(tree, sh(&work, &["write-tree"]));
        let note = &attempt.notes[0];
        assert!(note.contains(outcome), "{note}");
        assert!(!note.contains("excerpt"), "{note}");
        if formatter != Some("cat") {
            assert!(note.contains("kept Mergiraf's lib.rs"), "{note}");
        }
    }
}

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

#[test]
fn a_clean_merge_waits_for_checks_that_start_on_the_third_look() {
    let scene = scene(OURS, THEIRS);
    let delayed = r#"
if [ "$(wc -l < "$HOME/reads")" -le 2 ]; then
    echo 'no checks reported on the branch' >&2
    exit 1
fi"#;
    let attempt = merge(&scene, 1, "exit 1", &[("ON_CHECKS", delayed)]);
    assert_eq!(home(&scene, "ran"), None, "{}", attempt.log);
    assert_eq!(home(&scene, "reads").unwrap().lines().count(), 3);
    assert_eq!(attempt.revision()["head"], scene.tip());
    told_apart(&attempt, "merged by cm");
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
            vec![("CHECKS", TWINS), ("CM_SHIP_MINUTE_MS", "5")],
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
    scene.view = Some(seen(conflict(), &first.notes));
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
    let own = first.revision()["head"].as_str().unwrap().to_owned();
    let mut history = conflict();
    history.push(submission(6, &own));
    history.push(verdict(7, "review", "fix", "a finding"));
    scene.view = Some(seen(history, &first.notes));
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
    scene.view = Some(seen(history, &[]));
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
    fs::remove_file(scene.rig.path("bin/mergiraf")).unwrap();
    let path = system_path(&scene);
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

/// Every commit origin holds that has a file at its root's `.cm/`.
fn leaked(scene: &Scene) -> String {
    let origin = scene.rig.path("origin.git");
    sh(
        &origin,
        &["log", "--all", "--full-history", "--format=%H", "--", ".cm"],
    )
}

/// A `.gitignore` on main that shows every folder, which outranks `info/exclude`.
fn shows_every_folder(scene: &mut Scene) {
    let work = scene.rig.path("work");
    scene.main = commit(&work, &[(".gitignore", "!*/\n!.cm\n!.cm/**\n")], "show all");
}

#[test]
fn no_push_takes_the_claims_own_files_when_mains_gitignore_shows_them() {
    let adds_all = AGENT.replace("git add lib.rs", "git add --all\ntouch left");
    for (ours, theirs, checks, agent) in [
        (OURS, THEIRS, PASSED, false),
        (OURS, THEIRS, FAILED, true),
        ("fn mine() {}\n", "fn yours() {}\n", PASSED, true),
    ] {
        let mut scene = scene(ours, theirs);
        shows_every_folder(&mut scene);
        let attempt = merge(&scene, 1, &adds_all, &[("CHECKS", checks)]);
        let head = attempt.revision()["head"].as_str().unwrap().to_owned();
        assert_eq!(scene.tip(), head);
        assert_eq!(leaked(&scene), "", "{}", attempt.log);
        assert_eq!(home(&scene, "ran").is_some(), agent, "{}", attempt.log);
        if !agent {
            assert_eq!(head, pushed(&attempt), "cm's merge and nothing on top");
        }
    }
}

#[test]
fn a_commit_that_forces_the_claims_own_files_in_is_never_pushed() {
    let scene = scene("fn mine() {}\n", "fn yours() {}\n");
    let forces = AGENT.replace("git add lib.rs", "git add --force lib.rs .cm/claim.json");
    let attempt = merge(&scene, 1, &forces, &[]);
    let reason = attempt.report("/release")["reason"].to_string();
    assert!(reason.contains("holds the claim's own files"), "{reason}");
    assert_eq!(scene.tip(), scene.accepted);
}

/// The checks are read by the pull request's number: another head's say nothing of cm's.
#[test]
fn checks_that_pass_on_another_head_do_not_submit_cms_merge() {
    let scene = scene(OURS, THEIRS);
    let moves = r#"
if [ $(wc -l < "$HOME/reads") -ge 3 ]; then
    cd "$HOME/../work"
    git fetch -q origin card/demo/card-1
    git push -q origin "$(git commit-tree -p FETCH_HEAD -m other 'FETCH_HEAD^{tree}'):refs/heads/card/demo/card-1"
fi"#;
    let attempt = merge(&scene, 1, AGENT, &[("ON_CHECKS", moves)]);
    let own = pushed(&attempt);
    let said = told_apart(&attempt, &format!("goes to an agent: cm's merge {own} of "));
    assert!(said.contains("the branch moved: "), "{said}");
    // The other commit is someone's, so the agent's merge is not pushed over it.
    attempt.report("/release");
    assert_eq!(show(&scene, &scene.tip()), own);
}

#[test]
fn a_card_that_cannot_be_read_is_given_back_when_its_branch_may_hold_cms_merge() {
    let scene = scene(OURS, THEIRS);
    let kills = [("ON_CHECKS", r#"kill -KILL "$PPID""#)];
    let own = pushed(&merge(&scene, 1, "exit 1", &kills));
    let second = merge(&scene, 2, AGENT, &[("CARD", "unread")]);
    second.report("/release");
    assert_eq!(home(&scene, "ran"), None, "no agent goes on from {own}");
    assert_eq!(scene.tip(), own);
}

#[test]
fn a_refused_submission_is_not_logged_as_merged_by_cm() {
    let scene = scene(OURS, THEIRS);
    let attempt = merge(&scene, 1, "exit 1", &[("REFUSE", "yes")]);
    attempt.report("/result");
    assert!(attempt.said.is_empty(), "{:?}", attempt.said);
}

#[test]
fn a_branch_with_no_pull_request_is_a_read_that_failed() {
    let scene = scene(OURS, THEIRS);
    let attempt = merge(&scene, 1, AGENT, &[("PULL_STATE", "MISSING")]);
    attempt.report("/release");
    assert_eq!(scene.tip(), scene.accepted);
    let said = told_apart(&attempt, "goes to an agent: cm could not try mergiraf: ");
    let why = format!("gh api repos/o/r/pulls --method GET: no pull request from {BRANCH}");
    assert!(said.contains(&why), "{said}");
}

#[test]
fn a_pull_request_that_cannot_be_read_goes_to_an_agent_before_any_push() {
    let scene = scene(OURS, THEIRS);
    let attempt = merge(&scene, 1, AGENT, &[("UNREAD", "yes")]);
    let head = attempt.submitted()["head"].as_str().unwrap().to_owned();
    assert_eq!(
        show(&scene, &head),
        format!("{} {}", scene.accepted, scene.main)
    );
    let said = told_apart(&attempt, "goes to an agent: cm could not try mergiraf: ");
    assert!(said.contains("not logged in"), "{said}");
}
