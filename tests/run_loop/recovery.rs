use super::*;

const BRANCH: &str = "card/demo/card-1";

#[test]
fn retry_refetches_when_the_source_commits_and_becomes_clean() {
    recover("commit");
}

#[test]
fn retry_refetches_when_the_source_commits_and_detaches() {
    recover("detach");
}

#[test]
fn retry_recaptures_the_patch_when_the_source_commits_and_keeps_editing() {
    recover("dirty");
}

#[test]
fn retry_releases_when_the_source_moves_during_both_captures() {
    recover("moving");
}

#[test]
fn retry_retains_work_after_a_worker_is_killed_before_layout() {
    recover("kill");
}

#[test]
fn retry_uses_the_newest_completed_setup_across_a_gap() {
    recover("latest");
}

#[test]
fn retry_retains_work_after_origin_fails_during_setup() {
    recover("origin");
}

#[test]
fn retry_retains_work_after_an_unfinished_merge_blocks_setup() {
    recover("merge");
}

#[test]
fn retry_refuses_ambiguous_source_launches_after_restore() {
    recover("restore");
}

fn recover(scenario: &str) {
    let rig = Rig::new();
    let attempts = match scenario {
        "commit" | "detach" | "dirty" | "moving" => 2,
        "latest" => 4,
        _ => 3,
    };
    tool(
        &rig.path("bin"),
        "harness",
        r#"
set -eu
launch=${PWD##*/}
if [ "$launch" = "$(cat "$HOME/launch-1")" ] ||
   { [ "$RECOVERY_SCENARIO" = restore ] && [ "$launch" = "$(cat "$HOME/launch-2")" ]; }; then
    echo private > private-commit
    git add private-commit
    git commit -qm 'Private commit'
    if [ "$RECOVERY_SCENARIO" = merge ]; then
        git checkout -qb side
        echo side > side
        git add side
        git commit -qm 'Side commit'
        git checkout -q -
        git merge --no-ff --no-commit side
    fi
    echo "$launch" > pending
    exit 1
fi
if [ "$RECOVERY_SCENARIO" = latest ] && [ "$launch" = "$(cat "$HOME/launch-2")" ]; then
    test "$(cat pending)" = "$(cat "$HOME/launch-1")"
    echo latest > latest-commit
    git add latest-commit
    git commit -qm 'Second private commit'
    echo "$launch" > pending
    exit 1
fi
printf '{"ask":"Retry reached its harness"}' > .cm/result.json
"#,
    );
    let home = rig.path("home");
    let trees = rig.path("trees/build");
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let case = scenario.to_owned();
    let released = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        let starts = api.starts.borrow().get("build").map_or(0, BTreeSet::len);
        if req.path == DEMAND
            && starts > 0
            && starts < attempts
            && (released.get() == starts || home.join("killed").exists())
        {
            return (200, api.demand.to_string());
        }
        let (status, body) = api.answer(req);
        if req.path.ends_with("/claims") {
            let claim = req.json();
            let launch = claim["launch"].as_str().unwrap();
            fs::write(home.join(format!("launch-{starts}")), launch).unwrap();
            let mut body: Value = serde_json::from_str(&body).unwrap();
            body["claim"] = json!(format!("claim-attempt-{starts}"));
            body["generation"] = json!(if case == "restore" {
                starts.saturating_sub(1).max(1)
            } else {
                starts
            });
            return (status, body.to_string());
        }
        if req.path.ends_with("/release") {
            if case == "merge" && req.path.ends_with("/claim-attempt-2/release") {
                let launch = fs::read_to_string(home.join("launch-1")).unwrap();
                sh(&trees.join(launch), &["merge", "--abort"]);
            }
            released.set(released.get() + 1);
        }
        if req.path.ends_with("/release") || req.path.ends_with("/asks") {
            let mut body: Value = serde_json::from_str(&body).unwrap();
            body["receipt"]["card"] = json!("card-1");
            return (status, body.to_string());
        }
        (status, body)
    });

    // Change the old clone after Git has populated the new clone's FETCH_HEAD.
    // The same wrapper can also stop the middle worker before or after transfer.
    let mut command = rig.git_wrapper(
        &api,
        r#"
set -eu
intervening=2
if [ "$RECOVERY_SCENARIO" = latest ]; then intervening=3; fi
if [ "$#" -ge 2 ] && [ -f "$HOME/launch-$intervening" ] &&
   [ "${2##*/}" = "$(cat "$HOME/launch-$intervening")" ]; then
    case "$RECOVERY_SCENARIO ${7-} ${8-}" in
    "commit fetch --quiet"|"detach fetch --quiet"|"dirty fetch --quiet"|"moving fetch --quiet")
        if [ "$RECOVERY_SCENARIO" = moving ] || mkdir "$HOME/advanced" 2>/dev/null; then
            "$CM_TEST_REAL_GIT" "$@"
            old="$(dirname "$2")/$(cat "$HOME/launch-1")"
            if [ "$RECOVERY_SCENARIO" = moving ]; then
                echo moved >> "$old/pending"
            fi
            "$CM_TEST_REAL_GIT" -C "$old" add pending
            "$CM_TEST_REAL_GIT" -C "$old" commit -qm 'Commit the pending edit'
            case "$RECOVERY_SCENARIO" in
                detach) "$CM_TEST_REAL_GIT" -C "$old" checkout -q --detach ;;
                dirty) echo late > "$old/late" ;;
            esac
            exit 0
        fi
        ;;
    "kill fetch --quiet"|"latest fetch --quiet")
        kill -KILL "$PPID"
        touch "$HOME/killed"
        exit 1
        ;;
    "origin ls-remote origin")
        echo 'test origin unavailable' >&2
        exit 1
        ;;
    esac
fi
"#,
    );
    command
        .env("RECOVERY_SCENARIO", scenario)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
    let runner = rig.run_with(command, "1");
    let report = format!("/claim-attempt-{attempts}");
    let release = format!("{report}/release");
    let ask = format!("{report}/asks");
    let result = until(|| {
        requests(&api, &release)
            .into_iter()
            .chain(requests(&api, &ask))
            .next()
    });
    runner.stop();

    let launch = |n| fs::read_to_string(rig.path(&format!("home/launch-{n}"))).unwrap();
    let tree = |n| rig.path("trees/build").join(launch(n));
    let old = tree(1);
    let middle = tree(2);
    let new = tree(attempts);
    assert_ne!(old, new);
    assert_eq!(requests(&api, "/claims").len(), attempts);
    if scenario == "restore" {
        assert!(result.path.ends_with(&release), "{}", result.body);
        let body = result.json();
        let reason = body["reason"].as_str().unwrap();
        assert!(reason.contains("ambiguous"), "{reason}");
        for n in 1..=2 {
            assert!(reason.contains(&launch(n)), "{reason}");
            assert_eq!(
                fs::read_to_string(tree(n).join("pending")).unwrap().trim(),
                launch(n)
            );
        }
        assert!(!new.join(".cm/claim.json").exists());
        return;
    }
    if scenario == "moving" {
        assert!(result.path.ends_with(&release), "{}", result.body);
        let body = result.json();
        let reason = body["reason"].as_str().unwrap();
        assert!(
            reason.contains("both attempts to keep its work"),
            "{reason}"
        );
        assert_eq!(
            sh(&old, &["show", "HEAD:pending"]),
            format!("{}\nmoved\nmoved", launch(1))
        );
        assert!(!new.join(".cm/claim.json").exists());
        assert!(!new.join("pending").exists());
        return;
    }
    if scenario == "latest" {
        assert!(result.path.ends_with(&ask), "{}", result.body);
        assert!(rig.path("home/killed").exists());
        let skipped = tree(3);
        assert!(!skipped.join(".cm/claim.json").exists());
        assert!(!skipped.join("latest-commit").exists());
        assert_eq!(sh(&new, &["branch", "--show-current"]), BRANCH);
        assert_eq!(sh(&new, &["show", "HEAD:private-commit"]), "private");
        assert_eq!(sh(&new, &["show", "HEAD:latest-commit"]), "latest");
        assert_eq!(sh(&new, &["show", "HEAD:pending"]), launch(2));
        assert_eq!(
            sh(&new, &["rev-parse", "HEAD^"]),
            sh(&middle, &["rev-parse", BRANCH])
        );
        return;
    }
    if attempts == 3 {
        assert_ne!(middle, new);
        assert!(!middle.join(".cm/claim.json").exists());
        let reports = requests(&api, "/claim-attempt-2/release");
        if scenario == "kill" {
            assert!(rig.path("home/killed").exists());
            assert!(reports.is_empty());
            assert!(!middle.join("private-commit").exists());
        } else {
            assert_eq!(reports.len(), 1);
            let body = reports[0].json();
            let reason = body["reason"].as_str().unwrap();
            if scenario == "origin" {
                assert!(reason.contains("test origin unavailable"), "{reason}");
                assert_eq!(sh(&middle, &["show", "HEAD:private-commit"]), "private");
                assert_eq!(
                    fs::read_to_string(middle.join("pending")).unwrap().trim(),
                    launch(1)
                );
            } else {
                assert!(reason.contains("Git operation is in progress"), "{reason}");
            }
        }
    }
    assert!(result.path.ends_with(&ask), "{}", result.body);
    assert_eq!(sh(&new, &["branch", "--show-current"]), BRANCH);
    assert_eq!(sh(&new, &["show", "HEAD:private-commit"]), "private");
    assert_eq!(sh(&new, &["show", "HEAD:pending"]), launch(1));
    let source_tip = sh(&old, &["rev-parse", BRANCH]);
    if scenario == "dirty" {
        assert_eq!(sh(&new, &["show", "HEAD:late"]), "late");
        assert_eq!(fs::read_to_string(old.join("late")).unwrap(), "late\n");
    }
    let recovered = if matches!(scenario, "commit" | "detach") {
        "HEAD"
    } else {
        "HEAD^"
    };
    assert_eq!(sh(&new, &["rev-parse", recovered]), source_tip);
}
