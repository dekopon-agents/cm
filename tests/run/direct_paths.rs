use super::*;

const SOURCE: &str = ".github/workflows/source.yml";
const MANIFESTS: &str = ".github/workflows/manifests.yaml";
const WATCH_SOURCE: &str =
    "name: Source\non:\n  push:\n    branches: [main]\n    paths: ['src/**']\n";
const WATCH_MANIFESTS: &str = "name: Manifests
on:
  pull_request:
  push:
    paths:
      - Cargo.toml
      - 'crates/**/Cargo.toml'
";

fn watched(source: &str) -> (World, PathBuf, String) {
    workflows(
        "['Source', 'Manifests']",
        &[
            (SOURCE, source),
            (MANIFESTS, WATCH_MANIFESTS),
            ("src/old", "old"),
        ],
    )
}

const BUILD: &str = "name: Build
on:
  push:
    paths: ['packages/**/*.yaml', 'guides/**']
";
const PROBE: &str = "name: Probe
on:
  push:
    paths: ['service/**', '!service/**.md', 'service/config/**']
";

fn build_and_probe() -> (World, PathBuf, String) {
    workflows(
        "['Build', 'Probe']",
        &[
            (".github/workflows/build.yml", BUILD),
            (".github/workflows/probe.yml", PROBE),
            ("packages/old.yaml", "old"),
        ],
    )
}

fn workflows(names: &str, files: &[(&str, &str)]) -> (World, PathBuf, String) {
    let (w, origin, _) = granting(&format!("repository = 'o/r'\nworkflows = {names}\n"));
    let c = &w.checkout;
    sh(c, &["config", "user.email", "t@example.invalid"]);
    sh(c, &["config", "user.name", "t"]);
    let parent = commit(c, files, "watch paths");
    (w, origin, parent)
}

fn review(w: &mut World, files: &[&str]) {
    let c = &w.checkout;
    for file in files {
        let path = c.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "reviewed\n").unwrap();
    }
    sh(c, &["add", "--all"]);
    sh(c, &["commit", "-qm", "reviewed"]);
    w.r = sh(c, &["rev-parse", "HEAD"]);
    sh(c, &["push", "-q", "origin", "+HEAD:refs/pull/7/head"]);
}

fn absent(w: &World, notes: &[String]) -> Shipped {
    let mut calls = landing_calls(&w.r);
    calls[1] = (RUNS, vec![listed(&[])]);
    direct(w, notes, &calls, |_| {})
}

#[test]
fn docs_and_recovery_use_one_listing_of_the_landed_commit() {
    one_listing_and_recovery(
        watched(WATCH_SOURCE),
        "docs/guide.md",
        "Source: excluded by paths; Manifests: excluded by paths",
        SOURCE,
        &WATCH_SOURCE.replace("src/**", "docs/**"),
    );
}

#[test]
fn directory_misses_exclude_both_workflows_on_push_and_recovery() {
    one_listing_and_recovery(
        build_and_probe(),
        "archive/notes.md",
        "Build: excluded by paths; Probe: excluded by paths",
        ".github/workflows/build.yml",
        &BUILD.replace("guides/**", "archive/**"),
    );
}

fn one_listing_and_recovery(
    (mut w, origin, parent): (World, PathBuf, String),
    file: &str,
    excluded: &str,
    workflow: &str,
    changed: &str,
) {
    review(&mut w, &[file]);
    let s = absent(&w, &[]);
    let landed = main_of(&origin);
    s.accepted(&landed);
    s.same_claim();
    proves(&origin, &landed, &parent, &w.r);
    let note = landing(&w.r, &landed, &parent);
    assert_eq!(s.notes[0], note);
    assert_eq!(s.notes[1], format!("runs on {landed}: {excluded}"));
    assert!(s.notes[2].contains("no runs required by paths"));
    let calls = [
        READ.to_owned(),
        runs_on(&landed),
        holds_on(&landed),
        READ.to_owned(),
        format!(
            "pr close 7 -R o/r --comment Landed on main as {landed}, and the runs on it passed."
        ),
    ];
    assert_eq!(w.log("log"), calls);

    sh(&w.checkout, &["checkout", "-q", "--detach", &landed]);
    let moved = commit(&w.checkout, &[(workflow, changed)], "watch the file now");
    sh(&w.checkout, &["checkout", "-q", "--detach", &w.other]);
    let again = absent(&w, &[note]);
    again.accepted(&landed);
    again.same_claim();
    again.marks(&[]);
    assert_eq!(again.notes, s.notes[1..]);
    assert_eq!(main_of(&origin), moved);
    assert_eq!(w.log("log"), [calls.clone(), calls].concat());
}

#[test]
fn recovery_keeps_the_parent_workflows_and_does_not_repeat_the_exclusion() {
    let (mut w, origin, parent) = watched(WATCH_SOURCE);
    review(&mut w, &["src/new"]);
    let mut calls = landing_calls(&w.r);
    calls[1] = (RUNS, vec![listed(&[(1, "Source", "in_progress", "")])]);
    let first = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    first.asked("the runs of Source on it did not finish in 10 minutes");
    assert_eq!(
        first.notes,
        [
            landing(&w.r, &landed, &parent),
            format!("runs on {landed}: Manifests: excluded by paths"),
        ]
    );
    let moved = grant_on(
        &w,
        &landed,
        "repository = 'o/r'\nworkflows = ['Manifests']\n",
    );
    let again = absent(&w, &first.notes);
    again.asked(&format!(
        "landed as {landed}, but no run appeared for Source after 5 minutes"
    ));
    again.marks(&[]);
    assert!(again.notes.is_empty());
    assert_eq!(main_of(&origin), moved);
    assert_eq!(w.count(&runs_on(&landed)), 11 + 6);
}

#[test]
fn a_listed_success_and_an_exclusion_finish_together() {
    let (mut w, origin, _) = watched(WATCH_SOURCE);
    review(&mut w, &["src/new", "docs/Cargo.toml"]);
    let mut calls = landing_calls(&w.r);
    calls[1] = (RUNS, vec![listed(&[(9, "Source", "completed", "success")])]);
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.accepted(&landed);
    assert_eq!(
        s.notes[1],
        format!("runs on {landed}: Manifests: excluded by paths")
    );
    assert!(s.notes[2].contains("Source: run 9 success"));
    assert_eq!(s.notes.join("\n").matches("excluded by paths").count(), 1);
    assert_eq!(w.count(&runs_on(&landed)), 1);
}

#[test]
fn matching_changes_ask_at_grace_without_closing_or_reverting() {
    for (change, missing) in [
        ("delete", "Source"),
        ("rename", "Source"),
        ("Cargo.toml", "Manifests"),
        ("crates/Cargo.toml", "Manifests"),
        ("crates/a/b/Cargo.toml", "Manifests"),
        ("mixed", "Source, Manifests"),
    ] {
        let (mut w, origin, parent) = watched(WATCH_SOURCE);
        match change {
            "delete" => {
                sh(&w.checkout, &["rm", "src/old"]);
            }
            "rename" => {
                sh(&w.checkout, &["mv", "src/old", "new"]);
            }
            _ => {}
        }
        let files: &[&str] = match change {
            "delete" | "rename" => &[],
            "mixed" => &["docs/text", "src/new", "crates/a/Cargo.toml"],
            _ => &[change],
        };
        review(&mut w, files);
        let s = absent(&w, &[]);
        let landed = main_of(&origin);
        s.asked(&format!(
            "landed as {landed}, but no run appeared for {missing} after 5 minutes"
        ));
        let mut notes = vec![landing(&w.r, &landed, &parent)];
        for name in ["Source", "Manifests"] {
            if !missing.contains(name) {
                notes.push(format!("runs on {landed}: {name}: excluded by paths"));
            }
        }
        assert_eq!(s.notes, notes);
        s.marks(&["set"]);
        proves(&origin, &landed, &parent, &w.r);
        assert_eq!(
            w.log("log"),
            [vec![READ.to_owned()], vec![runs_on(&landed); 6]].concat()
        );
    }
}

#[test]
fn guides_wait_only_for_build() {
    let (mut w, origin, parent) = build_and_probe();
    review(&mut w, &["guides/start.md"]);
    let mut calls = landing_calls(&w.r);
    calls[1] = (
        RUNS,
        vec![
            listed(&[(1, "Build", "in_progress", "")]),
            listed(&[(1, "Build", "completed", "success")]),
        ],
    );
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.accepted(&landed);
    assert_eq!(s.notes[0], landing(&w.r, &landed, &parent));
    assert_eq!(
        s.notes[1],
        format!("runs on {landed}: Probe: excluded by paths")
    );
    assert!(s.notes[2].contains("Build: run 1 success"));
    assert_eq!(w.count(&runs_on(&landed)), 2);
    assert_eq!(w.log("log").len(), 6);
}

#[test]
fn possible_package_and_service_matches_keep_grace() {
    for (files, possible, excluded) in [
        (&["packages/new.yaml"][..], "Build", "Probe"),
        (&["packages/a/new.yaml"], "Build", "Probe"),
        (&["archive/notes.md", "packages/new.yaml"], "Build", "Probe"),
        (&[], "Build", "Probe"),
        (&["service/readme.md"], "Probe", "Build"),
    ] {
        let (mut w, origin, _) = build_and_probe();
        if files.is_empty() {
            sh(&w.checkout, &["mv", "packages/old.yaml", "old.yaml"]);
        }
        review(&mut w, files);
        let s = absent(&w, &[]);
        let landed = main_of(&origin);
        s.accepted(&landed);
        assert_eq!(w.count(&runs_on(&landed)), 6);
        assert_eq!(
            s.notes[1],
            format!("runs on {landed}: {excluded}: excluded by paths")
        );
        assert!(s.notes[2].contains(&format!(
            "{possible}: no run after 5 minutes, counted as passed"
        )));
    }
}

#[test]
fn a_known_match_in_a_mixed_list_still_requires_a_run() {
    for (file, missing, excluded) in [
        ("guides/start.md", "Build", "Probe"),
        ("service/config/readme.md", "Probe", "Build"),
    ] {
        let (mut w, origin, _) = build_and_probe();
        review(&mut w, &[file]);
        let s = absent(&w, &[]);
        let landed = main_of(&origin);
        s.asked(&format!(
            "landed as {landed}, but no run appeared for {missing} after 5 minutes"
        ));
        assert_eq!(
            s.notes[1],
            format!("runs on {landed}: {excluded}: excluded by paths")
        );
        assert_eq!(w.count(&runs_on(&landed)), 6);
        assert!(!closes(&w));
    }
}

#[test]
fn the_first_listing_notes_an_exclusion_even_if_the_next_lists_a_failure() {
    let (mut w, origin, parent) = build_and_probe();
    review(&mut w, &["guides/start.md"]);
    let runs = vec![
        listed(&[(1, "Build", "in_progress", "")]),
        listed(&[
            (1, "Build", "completed", "success"),
            (2, "Probe", "completed", "failure"),
        ]),
    ];
    let s = direct(&w, &[], &[(READ, vec![ok(pr(&w.r))]), (RUNS, runs)], |_| {});
    let revert = main_of(&origin);
    let landed = sh(&origin, &["rev-parse", &format!("{revert}^")]);
    let why = format!("run 2 of Probe on {landed} ended failure");
    s.finding(
        "conflict",
        &format!("the merge with the base fails checks: {why}; reverted as {revert}"),
    );
    assert_eq!(
        s.notes,
        [
            landing(&w.r, &landed, &parent),
            format!("runs on {landed}: Probe: excluded by paths"),
            format!("reverting {landed} as {revert}: {why}"),
        ]
    );
    assert_eq!(w.count(&runs_on(&landed)), 2);
}

#[test]
fn a_gap_in_listings_does_not_exclude_a_run_already_in_progress() {
    let (mut w, origin, parent) = watched(WATCH_SOURCE);
    review(&mut w, &["docs/guide"]);
    let mut calls = landing_calls(&w.r);
    calls[1] = (
        RUNS,
        vec![
            listed(&[(1, "Source", "in_progress", "")]),
            listed(&[]),
            listed(&[(1, "Source", "completed", "success")]),
        ],
    );
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.accepted(&landed);
    assert_eq!(w.count(&runs_on(&landed)), 3);
    assert_eq!(s.notes[0], landing(&w.r, &landed, &parent));
    assert_eq!(
        s.notes[1],
        format!("runs on {landed}: Manifests: excluded by paths")
    );
    assert!(s.notes[2].contains("Source: run 1 success"));
    assert_eq!(s.notes.join("\n").matches("excluded by paths").count(), 1);
}

#[test]
fn retry_compares_only_with_the_parent_that_landed() {
    let (mut w, origin, parent) = watched(WATCH_SOURCE);
    review(&mut w, &["src/new", "docs/guide"]);
    let moved = on_main(&w, &parent, "src/new", "reviewed\n");
    let mut calls = landing_calls(&w.r);
    calls[1] = (RUNS, vec![listed(&[])]);
    let s = direct(&w, &[], &calls, |api| {
        api.moves = Some((origin.clone(), moved.clone()))
    });
    let landed = main_of(&origin);
    s.accepted(&landed);
    proves(&origin, &landed, &moved, &w.r);
    assert_eq!(s.notes[1], landing(&w.r, &landed, &moved));
    assert!(s.notes[2].contains("Source: excluded by paths"));
    assert_eq!(w.count(&runs_on(&landed)), 1);
}

#[test]
fn listed_red_wins_even_after_grace_or_outside_paths() {
    for (file, waits, red) in [
        ("src/new", 4, "Source"),
        ("src/new", 6, "Source"),
        ("src/new", 6, "Manifests"),
        ("docs/text", 0, "Source"),
    ] {
        let (mut w, origin, parent) = watched(WATCH_SOURCE);
        review(&mut w, &[file]);
        let earlier = if waits == 6 {
            listed(&[(1, "Manifests", "in_progress", "")])
        } else {
            listed(&[])
        };
        let mut runs = vec![earlier; waits];
        runs.push(listed(&[(2, red, "completed", "failure")]));
        let s = direct(&w, &[], &[(READ, vec![ok(pr(&w.r))]), (RUNS, runs)], |_| {});
        let revert = main_of(&origin);
        let landed = sh(&origin, &["rev-parse", &format!("{revert}^")]);
        proves(&origin, &landed, &parent, &w.r);
        let why = format!("run 2 of {red} on {landed} ended failure");
        s.finding(
            "conflict",
            &format!("the merge with the base fails checks: {why}; reverted as {revert}"),
        );
        assert_eq!(w.count(&runs_on(&landed)), waits + 1);
    }
}

#[test]
fn a_missing_match_waits_for_a_listed_run_to_finish() {
    let (mut w, origin, _) = watched(WATCH_SOURCE);
    review(&mut w, &["src/new", "Cargo.toml"]);
    let mut runs = vec![listed(&[(1, "Manifests", "in_progress", "")]); 6];
    runs.push(listed(&[(1, "Manifests", "completed", "success")]));
    let mut calls = landing_calls(&w.r);
    calls[1] = (RUNS, runs);
    let s = direct(&w, &[], &calls, |_| {});
    let landed = main_of(&origin);
    s.asked(&format!(
        "landed as {landed}, but no run appeared for Source after 5 minutes"
    ));
    assert_eq!(w.count(&runs_on(&landed)), 7);
    assert!(!closes(&w));
}

#[test]
fn unrelated_changes_miss_negative_lists_and_directory_globs() {
    for source in [
        WATCH_SOURCE.replace("'src/**'", "'src/**', '!src/old'"),
        WATCH_SOURCE.replace("src/**", "src/*.rs"),
        WATCH_SOURCE.replace("src/**", "doc/*.rs"),
    ] {
        let (mut w, origin, _) = watched(&source);
        review(&mut w, &["docs/text"]);
        let s = absent(&w, &[]);
        let landed = main_of(&origin);
        s.accepted(&landed);
        assert_eq!(w.count(&runs_on(&landed)), 1);
        assert_eq!(
            s.notes[1],
            format!("runs on {landed}: Source: excluded by paths; Manifests: excluded by paths")
        );
    }
}

#[test]
fn ambiguity_and_unsupported_filters_keep_grace_for_that_name() {
    for source in [
        WATCH_SOURCE.replace("'src/**'", "'src/**', '!src/old', 'docs/*.rs'"),
        WATCH_SOURCE.replace("src/**", "**/*.rs"),
        WATCH_SOURCE.replace("src/**", "doc/?s/text"),
        WATCH_SOURCE.replace("src/**", "!src/old"),
        WATCH_SOURCE.replace("branches: [main]", "branches: [other]"),
        WATCH_SOURCE.replace("paths:", "paths-ignore:"),
        WATCH_SOURCE.to_owned(),
    ] {
        let (mut w, origin, _) = watched(&source);
        if source == WATCH_SOURCE {
            commit(
                &w.checkout,
                &[(".github/workflows/other.yml", &source)],
                "duplicate name",
            );
        }
        review(&mut w, &["docs/text"]);
        let s = absent(&w, &[]);
        let landed = main_of(&origin);
        s.accepted(&landed);
        assert_eq!(w.count(&runs_on(&landed)), 6);
        assert_eq!(w.log("log").len(), 10);
        assert_eq!(
            s.notes[1],
            format!("runs on {landed}: Manifests: excluded by paths")
        );
        assert!(s.notes[2].contains("Source: no run after 5 minutes, counted as passed"));
        assert_eq!(s.notes.join("\n").matches("excluded by paths").count(), 1);
    }
}

#[test]
fn changed_definitions_and_incomplete_comparisons_keep_grace() {
    for definition in [true, false] {
        let (mut w, origin, _) = watched(WATCH_SOURCE);
        if definition {
            std::fs::write(
                w.checkout.join(SOURCE),
                WATCH_SOURCE.replace("src/**", "lib/**"),
            )
            .unwrap();
        } else {
            fail_one_fetch(&w, "diff-tree");
        }
        review(&mut w, &["Cargo.toml"]);
        let s = absent(&w, &[]);
        let landed = main_of(&origin);
        s.accepted(&landed);
        assert_eq!(w.count(&runs_on(&landed)), 6);
        assert_eq!(s.notes[1].matches("counted as passed").count(), 2);
        if !definition {
            assert!(
                s.said().1.contains("fatal: unable to access origin"),
                "{:?}",
                s.said()
            );
        }
    }
}

#[test]
fn an_unverified_parent_keeps_grace_and_still_needs_tree_proof() {
    let (mut w, origin, wrong) = watched(WATCH_SOURCE);
    let parent = commit(&w.checkout, &[("docs/before", "before")], "more docs");
    review(&mut w, &["docs/text"]);
    let landed = landed_by_hand(&w, &origin, &parent);
    let s = absent(&w, &[landing(&w.r, &landed, &wrong)]);
    s.asked("whose tree is not the reviewed head");
    assert_eq!(w.count(&runs_on(&landed)), 6);
}

#[test]
fn hand_merges_keep_grace_and_never_revert() {
    let (mut w, origin, parent) = watched(WATCH_SOURCE);
    review(&mut w, &["src/new"]);
    let merge = landed_by_hand(&w, &origin, &parent);
    let read = (READ, vec![ok(merged(&w.r, &merge))]);
    let s = direct(&w, &[], &[read.clone(), (RUNS, vec![listed(&[])])], |_| {});
    s.accepted(&merge);
    assert_eq!(w.count(&runs_on(&merge)), 6);
    let red = listed(&[(3, "Manifests", "completed", "failure")]);
    let again = direct(&w, &[], &[read, (RUNS, vec![red])], |_| {});
    again.asked("The maintainer merged this pull request");
    again.marks(&[]);
    assert_eq!(main_of(&origin), merge);
}
