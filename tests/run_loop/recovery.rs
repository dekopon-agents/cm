use super::*;

const BRANCH: &str = "card/demo/card-1";

#[test]
fn retry_keeps_the_exact_working_tree_and_leaves_the_source_alone() {
    recover("tree");
}

#[test]
fn retry_preserves_crlf_when_text_auto_needs_the_staged_blob() {
    recover("crlf");
}

#[test]
fn retry_keeps_a_split_index_without_refreshing_the_shared_file() {
    recover("split");
}

#[test]
fn retry_keeps_an_untracked_file_moved_as_soon_as_add_finishes() {
    recover("after-add");
}

#[test]
fn retry_keeps_just_the_tip_for_a_clean_or_off_branch_source() {
    recover("clean");
    recover("off-branch");
}

#[test]
fn retry_refuses_conflicted_or_hidden_entries() {
    recover("conflict");
    recover("hidden");
}

#[test]
fn retry_keeps_a_same_size_edit_with_the_indexes_timestamp() {
    recover("racy");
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
fn retry_keeps_only_commits_after_an_unfinished_merge() {
    recover("merge");
}

#[test]
fn retry_keeps_only_commits_after_a_conflicting_merge() {
    recover("merge-conflict");
}

#[test]
fn retry_refuses_a_merge_during_a_bisect() {
    recover("merge-bisect");
}

#[test]
fn retry_refuses_ambiguous_source_launches_after_restore() {
    recover("restore");
}

#[test]
fn retry_refuses_ambiguous_source_launches_after_a_partial_restore() {
    recover("restore-partial");
}

fn recover(scenario: &str) {
    let rig = Rig::new();
    let generations: &[u64] = match scenario {
        "tree" | "crlf" | "split" | "after-add" | "clean" | "off-branch" | "conflict"
        | "hidden" | "racy" | "merge" | "merge-conflict" | "merge-bisect" => &[1, 2],
        "latest" => &[1, 2, 3, 4],
        "restore" => &[1, 2, 1, 2, 3],
        "restore-partial" => &[1, 2, 3, 2, 3, 4],
        _ => &[1, 2, 3],
    };
    let attempts = generations.len();
    tool(
        &rig.path("bin"),
        "harness",
        r#"
set -eu
launch=${PWD##*/}
case "$RECOVERY_SCENARIO" in
restore|restore-partial)
    first_refusal=4
    if [ "$RECOVERY_SCENARIO" = restore-partial ]; then first_refusal=5; fi
    if [ ! -f "$HOME/launch-$first_refusal" ]; then
        printf '%s\n' "$launch" > "committed-$launch"
        git add "committed-$launch"
        git commit -qm 'Private commit before or after restore'
        printf '%s\n' "$launch" > "pending-$launch"
        exit 1
    fi
    ;;
esac
if [ "$launch" = "$(cat "$HOME/launch-1")" ]; then
    echo private > private-commit
    git add private-commit
    if [ "$RECOVERY_SCENARIO" = tree ]; then
        echo original > edit
        echo cached > cached
        echo original > staged
        git add edit cached staged
    elif [ "$RECOVERY_SCENARIO" = crlf ]; then
        printf 'original\r\n' > edit
        git add edit
        echo '* text=auto' > .gitattributes
        git add .gitattributes
    fi
    git commit -qm 'Private commit'
    case "$RECOVERY_SCENARIO" in
    split)
        echo staged > pending
        git add pending
        git update-index --split-index
        git rev-parse --shared-index-path > "$HOME/shared"
        touch -t 202001010000 "$HOME/shared" "$(cat "$HOME/shared")"
        exit 1
        ;;
    crlf)
        printf 'staged\r\n' > edit
        git add edit
        printf 'working copy\r\n' > edit
        exit 1
        ;;
    tree)
        echo edited > edit
        rm source
        git rm -q --cached cached
        echo /cached >> .git/info/exclude
        chmod +x private-commit
        ln -s edit link
        printf '\000\377\n' > binary
        echo staged-only > staged
        # A stat match lets Git reuse this blob without hashing it again.
        touch -t 202001010000 staged
        git add staged
        # Adding these files must not freshen matching loose objects in
        # the old clone, whether staged or unreachable.
        cp staged pending
        git hash-object -w binary
        git add -f .cm/packet.md
        touch -r staged .git/objects/??/*
        git --no-optional-locks status --porcelain > "$HOME/status"
        cp .git/index "$HOME/index"
        git count-objects -v > "$HOME/objects"
        exit 1
        ;;
    clean) exit 1 ;;
    off-branch) git checkout -qb other ;;
    conflict)
        git update-index --force-remove source
        printf '100644 %s 2\tsource\n' "$(git rev-parse HEAD:source)" | git update-index --index-info
        ;;
    hidden)
        git update-index --assume-unchanged source
        echo hidden > source
        ;;
    merge|merge-conflict|merge-bisect)
        git rev-parse HEAD > "$HOME/tip"
        git checkout -qb side HEAD^
        echo side > side
        git add side
        if [ "$RECOVERY_SCENARIO" = merge-conflict ]; then
            echo conflicting > private-commit
            git add private-commit
        fi
        git commit -qm 'Side commit'
        git checkout -q -
        if [ "$RECOVERY_SCENARIO" = merge-bisect ]; then git bisect start; fi
        if [ "$RECOVERY_SCENARIO" = merge-conflict ]; then
            git merge --no-commit side || test "$?" = 1
            test -n "$(git ls-files -u)"
        else
            git merge --no-commit side
        fi
        cp .git/index "$HOME/index"
        cp private-commit "$HOME/private-commit"
        echo edited > source
        echo "$launch" > pending
        kill -KILL "$$"
        ;;
    esac
    if [ "$RECOVERY_SCENARIO" = racy ]; then
        # Keep both mtimes equal, far enough back that a fresh index copy is newer.
        git config core.trustctime false
        printf 'aaaa\n' > pending
        touch -t 202001010000 pending
        git add pending
        git commit -qm 'Track pending before the rewrite'
        touch -r pending .git/index
        cp -p pending "$HOME/pending-stat"
        printf 'bbbb\n' > pending
        touch -r "$HOME/pending-stat" pending
        echo untracked > extra
        test "$(git --no-optional-locks status --porcelain -- pending)" = ' M pending'
        touch "$HOME/racy-ready"
    else
        echo "$launch" > pending
    fi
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
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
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
            body["generation"] = json!(generations[starts - 1]);
            return (status, body.to_string());
        }
        if req.path.ends_with("/release") {
            released.set(released.get() + 1);
        }
        if req.path.ends_with("/release") || req.path.ends_with("/asks") {
            let mut body: Value = serde_json::from_str(&body).unwrap();
            body["receipt"]["card"] = json!("card-1");
            return (status, body.to_string());
        }
        (status, body)
    });

    let mut command = rig.git_wrapper(
        &api,
        r#"
set -eu
if [ "$RECOVERY_SCENARIO" = after-add ] && [ -n "${GIT_INDEX_FILE:-}" ]; then
    if [ "${9-}" = add ]; then
        "$CM_TEST_REAL_GIT" "$@"
        mv "$2/pending" "$2/away"
        echo "$2" >> "$HOME/moved"
        exit 0
    elif [ -f "$HOME/moved" ] && [ ! -f "$HOME/restored" ]; then
        # Undo the move after the next private-index command, before any
        # later status check could see a different set of paths.
        "$CM_TEST_REAL_GIT" "$@"
        old=$(cat "$HOME/moved")
        mv "$old/away" "$old/pending"
        touch "$HOME/restored"
        exit 0
    fi
fi
intervening=2
if [ "$RECOVERY_SCENARIO" = latest ]; then intervening=3; fi
if [ "$#" -ge 2 ] && [ -f "$HOME/launch-$intervening" ] &&
   [ "${2##*/}" = "$(cat "$HOME/launch-$intervening")" ]; then
    case "$RECOVERY_SCENARIO ${7-} ${8-}" in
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
    command.env("RECOVERY_SCENARIO", scenario);
    let runner = rig.run_with(command, "1");
    // Give each start its own deadline. Even a worker killed during setup claims first.
    for n in 1..=attempts {
        calls(&api, "/claims", n);
    }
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

    let response = result.json();
    let launch = |n| fs::read_to_string(rig.path(&format!("home/launch-{n}"))).unwrap();
    let tree = |n| rig.path("trees.noindex/build").join(launch(n));
    let old = tree(1);
    let middle = tree(2);
    let new = tree(attempts);
    assert_ne!(old, new);
    assert_eq!(requests(&api, "/claims").len(), attempts);
    if scenario.starts_with("restore") {
        for n in [attempts - 1, attempts] {
            let route = format!("/claim-attempt-{n}/release");
            let reports = requests(&api, &route);
            assert_eq!(reports.len(), 1, "missing {route}: {}", response);
            let body = reports[0].json();
            let reason = body["reason"].as_str().unwrap();
            assert!(reason.contains("ambiguous"), "{reason}");
            for launch_number in [attempts - 4, attempts - 2] {
                assert!(reason.contains(&launch(launch_number)), "{reason}");
            }
            assert!(!tree(n).join(".cm/claim.json").exists());
        }
        for n in 1..=(attempts - 2) {
            let id = launch(n);
            assert_eq!(sh(&tree(n), &["show", &format!("HEAD:committed-{id}")]), id);
            assert_eq!(
                fs::read_to_string(tree(n).join(format!("pending-{id}")))
                    .unwrap()
                    .trim(),
                id
            );
        }
        return;
    }
    if matches!(scenario, "conflict" | "hidden" | "merge-bisect") {
        assert!(result.path.ends_with(&release), "{}", response);
        if scenario == "merge-bisect" {
            assert!(old.join(".git/MERGE_HEAD").exists());
        }
        let expected = match scenario {
            "conflict" => "a conflict is not resolved in source",
            "hidden" => "Git is told not to look at source",
            _ => "BISECT_LOG says a Git operation is in progress",
        };
        assert!(
            response["reason"].as_str().unwrap().contains(expected),
            "{}",
            response
        );
        assert!(!new.join(".cm/claim.json").exists());
        return;
    }
    if matches!(
        scenario,
        "clean" | "off-branch" | "merge" | "merge-conflict"
    ) {
        assert!(result.path.ends_with(&ask), "{}", response);
        assert_eq!(sh(&new, &["branch", "--show-current"]), BRANCH);
        let tip = sh(&new, &["rev-parse", "HEAD"]);
        assert_eq!(tip, sh(&old, &["rev-parse", BRANCH]));
        assert!(!new.join("pending").exists());
        if matches!(scenario, "clean" | "off-branch") {
            assert_eq!(old.join("pending").exists(), scenario == "off-branch");
            return;
        }
        assert_eq!(
            tip,
            fs::read_to_string(rig.path("home/tip")).unwrap().trim()
        );
        assert_eq!(
            fs::read_to_string(new.join("private-commit")).unwrap(),
            "private\n"
        );
        assert!(!new.join(".git/MERGE_HEAD").exists());
        assert!(sh(&new, &["status", "--porcelain"]).is_empty());

        assert_eq!(
            sh(&old, &["rev-parse", "MERGE_HEAD"]),
            sh(&old, &["rev-parse", "side"])
        );
        for (path, saved) in [
            (".git/index", "index"),
            ("private-commit", "private-commit"),
        ] {
            assert_eq!(
                fs::read(old.join(path)).unwrap(),
                fs::read(rig.path(&format!("home/{saved}"))).unwrap()
            );
        }
        assert_eq!(fs::read_to_string(old.join("side")).unwrap(), "side\n");
        assert_eq!(fs::read_to_string(old.join("source")).unwrap(), "edited\n");
        assert_eq!(
            fs::read_to_string(old.join("pending")).unwrap().trim(),
            launch(1)
        );

        let log = fs::read_to_string(rig.path(&format!("logs/build/{}.log", launch(2)))).unwrap();
        let notices: Vec<_> = log
            .lines()
            .filter(|line| line.contains("unfinished merge"))
            .collect();
        assert_eq!(notices.len(), 1, "{log}");
        assert!(notices[0].contains(old.to_str().unwrap()), "{log}");
        assert!(notices[0].contains("uncommitted"), "{log}");
        return;
    }
    if scenario == "split" {
        assert!(result.path.ends_with(&ask), "{}", response);
        assert_eq!(sh(&new, &["show", "HEAD:pending"]), "staged");
        let marker = rig.path("home/shared");
        let shared = old.join(fs::read_to_string(&marker).unwrap().trim());
        assert_eq!(
            fs::metadata(shared).unwrap().modified().unwrap(),
            fs::metadata(marker).unwrap().modified().unwrap()
        );
        return;
    }
    if scenario == "crlf" {
        assert!(result.path.ends_with(&ask), "{}", response);
        assert_eq!(
            sh(&new, &["rev-parse", "HEAD:edit"]),
            sh(&old, &["hash-object", "--no-filters", "edit"])
        );
        assert_eq!(fs::read(new.join("edit")).unwrap(), b"working copy\r\n");
        return;
    }
    if scenario == "tree" {
        assert!(result.path.ends_with(&ask), "{}", response);
        assert_eq!(
            sh(&new, &["rev-parse", "HEAD^"]),
            sh(&old, &["rev-parse", BRANCH])
        );
        assert_eq!(
            sh(
                &new,
                &["ls-tree", "-r", "--format=%(objectmode) %(path)", "HEAD"]
            ),
            "100644 binary\n100644 edit\n120000 link\n100644 pending\n100755 private-commit\n100644 staged"
        );
        for path in ["binary", "edit", "pending", "private-commit", "staged"] {
            assert_eq!(
                sh(&new, &["rev-parse", &format!("HEAD:{path}")]),
                sh(&old, &["hash-object", path])
            );
            assert_eq!(
                fs::read(new.join(path)).unwrap(),
                fs::read(old.join(path)).unwrap()
            );
        }
        assert_eq!(sh(&new, &["show", "HEAD:link"]), "edit");
        assert_eq!(fs::read_link(new.join("link")).unwrap(), Path::new("edit"));
        assert!(old.join("cached").is_file());
        let timestamp = fs::metadata(old.join("staged"))
            .unwrap()
            .modified()
            .unwrap();
        for path in ["pending", "binary"] {
            let oid = sh(&old, &["hash-object", path]);
            let blob = old.join(".git/objects").join(&oid[..2]).join(&oid[2..]);
            assert_eq!(
                fs::metadata(blob).unwrap().modified().unwrap(),
                timestamp,
                "{path}"
            );
        }
        assert_eq!(
            fs::read(old.join(".git/index")).unwrap(),
            fs::read(rig.path("home/index")).unwrap()
        );
        assert_eq!(
            sh(&old, &["--no-optional-locks", "status", "--porcelain"]),
            fs::read_to_string(rig.path("home/status")).unwrap().trim()
        );
        assert_eq!(
            sh(&old, &["count-objects", "-v"]),
            fs::read_to_string(rig.path("home/objects")).unwrap().trim()
        );
        return;
    }
    if scenario == "after-add" {
        assert!(rig.path("home/restored").is_file());
        assert_eq!(
            fs::read_to_string(old.join("pending")).unwrap().trim(),
            launch(1)
        );
        assert_eq!(
            fs::read_to_string(new.join("pending")).unwrap().trim(),
            launch(1)
        );
    }
    if scenario == "racy" {
        assert!(rig.path("home/racy-ready").is_file());
        assert!(result.path.ends_with(&ask), "{}", response);
        assert_eq!(sh(&new, &["show", "HEAD:pending"]), "bbbb");
        assert_eq!(sh(&new, &["show", "HEAD:extra"]), "untracked");
        assert_eq!(sh(&old, &["show", "HEAD:pending"]), "aaaa");
        assert_eq!(fs::read_to_string(old.join("pending")).unwrap(), "bbbb\n");
        return;
    }
    if scenario == "latest" {
        assert!(result.path.ends_with(&ask), "{}", response);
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
            assert!(reason.contains("test origin unavailable"), "{reason}");
            assert_eq!(sh(&middle, &["show", "HEAD:private-commit"]), "private");
            assert_eq!(
                fs::read_to_string(middle.join("pending")).unwrap().trim(),
                launch(1)
            );
        }
    }
    assert!(result.path.ends_with(&ask), "{}", response);
    assert_eq!(sh(&new, &["branch", "--show-current"]), BRANCH);
    assert_eq!(sh(&new, &["show", "HEAD:private-commit"]), "private");
    assert_eq!(sh(&new, &["show", "HEAD:pending"]), launch(1));
    let source_tip = sh(&old, &["rev-parse", BRANCH]);
    assert_eq!(sh(&new, &["rev-parse", "HEAD^"]), source_tip);
}
