use super::*;

fn view(card: &str, kind: &str) -> Value {
    let mut view = expired_view(&json!("worker"), 4_000_000_000);
    let (state, standing) = match kind {
        "working" => ("working", view["detail"]["standing"].clone()),
        "planned" | "cancelled" => (kind, json!({"kind":kind})),
        "submitted" => (
            kind,
            json!({"kind":kind,"stage":0,"submission":{"adopts":[]}}),
        ),
        "judged" => ("shipped", json!({"kind":kind,"verdict":"accept"})),
        "done" | "forced" => ("shipped", json!({"kind":kind,"submission":{"adopts":[]}})),
        _ => panic!("{kind}"),
    };
    view["line"]["card"] = json!(card);
    view["line"]["state"] = json!(state);
    view["detail"]["standing"] = standing;
    view
}

fn pass(rig: &Rig, api: &StandIn) -> (String, String) {
    let count = requests(api, "/health").len();
    let runner = rig.run(api, "60");
    calls(api, "/health", count + 1);
    text(&runner.stop())
}

fn log(rig: &Rig, launch: &str) -> PathBuf {
    rig.path(&format!("logs/build/{launch}.log"))
}

fn wait_for_exit(path: &Path) {
    let file = fs::File::open(path).unwrap();
    until(|| file.try_lock().ok());
}

#[test]
fn release_and_return_preserve_every_attempt_until_done() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "gh",
        r#"
case "$1 $2" in
"pr list") echo '[]' ;;
"pr create") echo https://forge.example.invalid/o/r/pull/1 ;;
"pr view") printf '{"url":"%s","headRefOid":"%s","isCrossRepository":false,"state":"OPEN"}\n' "$3" "$(git rev-parse HEAD)" ;;
*) exit 1 ;;
esac
"#,
    );
    tool(
        &rig.path("bin"),
        "harness",
        r#"
set -eu
case "$ATTEMPT" in
1)
    echo first > first
    git add first
    git commit -qm first
    git push -q origin HEAD:refs/heads/card/demo/one
    exit 1 ;;
2)
    test "$(cat first)" = first
    echo second > second ;;
3)
    test "$(cat first)" = first
    test "$(cat second)" = second
    echo third > third ;;
esac
echo '{"summary":"Publish changes"}' > .cm/result.json
"#,
    );
    let root = rig.path("trees/build");
    let mut launches = Vec::new();
    for generation in 1..=3 {
        let base = rig.basic(vec![lane("build", &["one"], 1, 0)]);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/cards/one") {
                return (200, view("ONE", "planned").to_string());
            }
            if req.path.ends_with("/claims") {
                let mut claim = claimed(req, &base.base);
                claim["generation"] = json!(generation);
                return (200, claim.to_string());
            }
            base.answer(req)
        });
        let mut command = rig.cmd(&api);
        command.env("ATTEMPT", generation.to_string());
        let runner = rig.run_with(command, "60");
        let claim = calls(&api, "/claims", 1).remove(0).json();
        let launch = claim["launch"].as_str().unwrap().to_owned();
        wait_for_exit(&log(&rig, &launch));
        runner.stop();
        let report = if generation == 1 {
            "/release"
        } else {
            "/result"
        };
        assert_eq!(
            requests(&api, report).len(),
            1,
            "{}",
            fs::read_to_string(log(&rig, &launch)).unwrap()
        );
        launches.push(launch);
        let state = if generation == 1 {
            "planned"
        } else {
            "submitted"
        };
        let idle = rig.basic(vec![]);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/cards/one") {
                return (200, view("one", state).to_string());
            }
            idle.answer(req)
        });
        pass(&rig, &api);
        assert_eq!(requests(&api, "/cards/one").len(), 1);
        assert!(launches.iter().all(|id| root.join(id).is_dir()));
        // Make recovery observable. The next worker cannot get these files from origin.
        if generation < 3 {
            sh(
                &rig.path("origin.git"),
                &["update-ref", "-d", "refs/heads/card/demo/one"],
            );
        }
    }
    let idle = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/one") {
            return (200, view("ONE", "done").to_string());
        }
        idle.answer(req)
    });
    let (out, err) = pass(&rig, &api);
    assert_eq!(requests(&api, "/cards/one").len(), 1);
    for id in launches {
        assert!(!root.join(&id).exists(), "{out} {err}");
        assert!(log(&rig, &id).is_file());
        assert_eq!(
            out.matches(&format!("removed lane=build launch={id} card=one"))
                .count(),
            1,
            "{out}"
        );
    }
}

#[test]
fn a_locked_log_prevents_launching_an_untracked_worker() {
    let rig = Rig::new();
    let base = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    create(&rig.path("logs/build"));
    let logs = rig.path("logs/build");
    let lock = Cell::new(None);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            let id = req.json()["launch"].as_str().unwrap().to_owned();
            let file = fs::File::create(logs.join(format!("{id}.log"))).unwrap();
            file.try_lock().unwrap();
            lock.set(Some(file));
        }
        base.answer(req)
    });
    let (out, err) = pass(&rig, &api);
    assert!(out.is_empty(), "{out}");
    assert!(err.contains("launch=") && err.contains(".log"), "{err}");
    assert!(requests(&api, "/claims").is_empty());
}

// Reconstruct independent attempts as a restarted loop sees them on disk.
fn attempt(rig: &Rig, id: &str) -> PathBuf {
    let tree = rig.path(&format!("trees/build/{id}"));
    sh(
        rig.dir.path(),
        &[
            "clone",
            "-q",
            "--no-local",
            "origin.git",
            tree.to_str().unwrap(),
        ],
    );
    create(&tree.join(".cm"));
    fs::write(tree.join(".git/info/exclude"), "/.cm/\n").unwrap();
    let claim = json!({"epoch":"DEMO","lane":"build","launch":id,"reap":[],
        "tip": sh(&tree, &["rev-parse", "HEAD"]), "direct":false,"card":id,"claim":"claim",
        "card_kind":"work","generation":1,"pins":[]});
    fs::write(tree.join(".cm/claim.json"), claim.to_string()).unwrap();
    create(&rig.path("logs/build"));
    fs::write(log(rig, id), "original log\n").unwrap();
    if id != "manual" {
        fs::write(
            rig.path(&format!("logs/build/{id}.setup.json")),
            r#"{"setup":"ready"}"#,
        )
        .unwrap();
    }
    tree
}

#[test]
fn finished_attempts_need_a_stopped_loop_worker_and_a_published_clean_clone() {
    let rig = Rig::new();
    let remove = ["cancelled", "forced", "judged"];
    let held = [
        "unsent",
        "staged",
        "dirty",
        "hidden",
        "hidden-delete",
        "untracked",
        "merge",
        "private",
        "detached",
    ];
    let skip = [
        "manual",
        "no-log",
        "bad-log",
        "busy",
        "working",
        "unknown",
        "restored",
        "wrong",
        "no-claim",
        "offline",
        "replaced",
        "other-epoch",
        "other-lane",
        "other-launch",
    ];
    let mut trees = BTreeMap::new();
    for id in remove.into_iter().chain(held).chain(skip) {
        trees.insert(id, attempt(&rig, id));
    }
    fs::write(trees["unsent"].join(".cm/unsent.json"), "never sent").unwrap();
    for id in ["staged", "dirty"] {
        fs::write(trees[id].join("source"), "pending").unwrap();
    }
    sh(&trees["staged"], &["add", "source"]);
    for id in ["hidden", "hidden-delete"] {
        sh(
            &trees[id],
            &["update-index", "--assume-unchanged", "source"],
        );
    }
    fs::write(trees["hidden"].join("source"), "hidden edit").unwrap();
    fs::remove_file(trees["hidden-delete"].join("source")).unwrap();
    for key in ["epoch", "lane", "launch"] {
        let file = trees[format!("other-{key}").as_str()].join(".cm/claim.json");
        let mut claim: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        claim[key] = json!("different");
        fs::write(file, claim.to_string()).unwrap();
    }
    fs::write(trees["untracked"].join("new"), "pending").unwrap();
    let head = sh(&trees["merge"], &["rev-parse", "HEAD"]);
    fs::write(trees["merge"].join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();
    for id in ["private", "detached"] {
        let tree = &trees[id];
        if id == "detached" {
            sh(tree, &["checkout", "-q", "--detach"]);
        } else {
            sh(tree, &["checkout", "-qb", "side"]);
        }
        sh(
            tree,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                "late",
                "--allow-empty",
            ],
        );
        if id == "private" {
            // A stale tracking ref must never count as publication.
            sh(tree, &["update-ref", "refs/remotes/origin/side", "HEAD"]);
            sh(tree, &["checkout", "-q", "main"]);
        }
    }
    fs::remove_file(trees["no-claim"].join(".cm/claim.json")).unwrap();
    fs::remove_file(log(&rig, "no-log")).unwrap();
    fs::remove_file(log(&rig, "bad-log")).unwrap();
    create(&log(&rig, "bad-log"));
    let locked = fs::File::open(log(&rig, "busy")).unwrap();
    locked.try_lock().unwrap();
    sh(
        &trees["offline"],
        &["remote", "set-url", "origin", "/no/such/origin"],
    );
    let base = rig.basic(vec![]);
    let replaced = log(&rig, "replaced");
    let api = StandIn::start(move |req, _| {
        if let Some(id) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            if id == "replaced" {
                fs::remove_file(&replaced).unwrap();
                fs::write(&replaced, "new log").unwrap();
            }
            if id == "unknown" {
                return (503, problem("store", "cannot read card"));
            }
            let mut reply = view(
                id,
                match id {
                    "working" | "forced" | "judged" => id,
                    _ => "cancelled",
                },
            );
            if id == "restored" {
                reply["lineage"] = json!("another");
            }
            if id == "wrong" {
                reply["line"]["card"] = json!("other");
            }
            return (200, reply.to_string());
        }
        base.answer(req)
    });
    let (out, err) = pass(&rig, &api);
    for id in remove {
        assert!(!trees[id].exists(), "{id}: {out} {err}");
        assert_eq!(fs::read_to_string(log(&rig, id)).unwrap(), "original log\n");
    }
    assert!(!log(&rig, "no-log").exists());
    for id in held.into_iter().chain(skip) {
        assert!(trees[id].is_dir(), "{id}: {out} {err}");
    }
    drop(locked);
    fs::remove_file(trees["unsent"].join(".cm/unsent.json")).unwrap();
    let (again, errors) = pass(&rig, &api);
    for id in held {
        let needle = format!("lane=build launch={id} card={id}");
        assert_eq!(err.matches(&needle).count(), 1, "{err}");
        assert!(!errors.contains(&needle), "{errors}");
    }
    for id in ["busy", "unsent"] {
        assert!(!trees[id].exists(), "{id}: {again} {errors}");
    }
}

#[test]
fn cancelled_worker_keeps_its_clone_until_exit_even_across_restart() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "harness",
        r#"
touch "$HOME/ready"
i=0
while [ ! -e "$HOME/finish" ] && [ "$i" -lt 600 ]; do
    sleep .05
    i=$((i + 1))
done
exit 1
"#,
    );
    let base = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/one") {
            return (200, view("one", "cancelled").to_string());
        }
        base.answer(req)
    });
    let runner = rig.run(&api, "60");
    until(|| rig.path("home/ready").exists().then_some(()));
    let claim = calls(&api, "/claims", 1).remove(0).json();
    let launch = claim["launch"].as_str().unwrap();
    let tree = rig.path("trees/build").join(launch);
    runner.stop();
    pass(&rig, &api);
    let kept = tree.is_dir();
    fs::write(rig.path("home/finish"), "").unwrap();
    wait_for_exit(&log(&rig, launch));
    assert!(kept);
    let (out, err) = pass(&rig, &api);
    assert!(!tree.exists(), "{out} {err}");
    assert!(log(&rig, launch).is_file());
}

#[test]
fn cleanup_holds_the_log_and_rechecks_after_a_slow_fetch() {
    let rig = Rig::new();
    let tree = attempt(&rig, "late");
    let unreadable = attempt(&rig, "unreadable");
    let base = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/late") {
            return (200, view("late", "done").to_string());
        }
        if req.path.ends_with("/cards/unreadable") {
            return (200, view("unreadable", "done").to_string());
        }
        base.answer(req)
    });
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *"/unreadable "*" status "*) echo "warning: could not open directory" >&2 ;;
    *"/late "*" fetch "*)
        touch "$HOME/fetch"
        i=0
        while [ ! -e "$HOME/resume" ] && [ "$i" -lt 300 ]; do
            sleep .05
            i=$((i + 1))
        done ;;
esac
"#,
    );
    let runner = rig.run_with(command, "60");
    until(|| rig.path("home/fetch").exists().then_some(()));
    let file = fs::File::open(log(&rig, "late")).unwrap();
    assert!(matches!(file.try_lock(), Err(fs::TryLockError::WouldBlock)));
    fs::write(tree.join("source"), "late edit").unwrap();
    fs::write(rig.path("home/resume"), "").unwrap();
    calls(&api, "/health", 1);
    let (out, err) = text(&runner.stop());
    assert!(tree.exists(), "{out} {err}");
    assert_eq!(
        fs::read_to_string(tree.join("source")).unwrap(),
        "late edit"
    );
    assert!(err.contains("uncommitted changes"), "{err}");
    assert!(err.contains("could not open directory"), "{err}");
    assert!(unreadable.is_dir());
}

fn finished(rig: &Rig) -> StandIn {
    let base = rig.basic(vec![]);
    StandIn::start(move |req, _| {
        if let Some(card) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            return (200, view(card, "done").to_string());
        }
        base.answer(req)
    })
}

#[test]
fn squash_merge_keeps_the_submitted_commit_on_the_pull_ref() {
    let rig = Rig::new();
    let work = rig.path("work");
    sh(&work, &["checkout", "-qb", "topic"]);
    fs::write(work.join("source"), "submitted").unwrap();
    sh(&work, &["commit", "-qam", "topic"]);
    sh(
        &work,
        &["push", "-q", "origin", "topic", "HEAD:refs/pull/1/head"],
    );
    let tree = attempt(&rig, "squashed");
    sh(&tree, &["checkout", "-q", "topic"]);
    sh(&work, &["checkout", "-q", "main"]);
    sh(&work, &["merge", "--squash", "topic"]);
    sh(&work, &["commit", "-qm", "squashed"]);
    sh(&work, &["push", "-q", "origin", "main", ":topic"]);
    let (out, err) = pass(&rig, &finished(&rig));
    assert!(!tree.exists(), "{out} {err}");
    assert!(out.contains("removed lane=build launch=squashed card=squashed"));
}

#[test]
fn late_head_and_side_commits_survive_an_empty_publication_check() {
    let rig = Rig::new();
    let api = finished(&rig);
    let main = attempt(&rig, "tip");
    let side = attempt(&rig, "side");
    let cwd = attempt(&rig, "cwd");
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" rev-list "*)
        "$CM_TEST_REAL_GIT" "$@" || exit 1
        case "$2" in
            */tip|*/.cm-removing-cwd) "$CM_TEST_REAL_GIT" -C "$2" commit --allow-empty -qm late ;;
            */side)
                oid=$("$CM_TEST_REAL_GIT" -C "$2" commit-tree HEAD^{tree} -p HEAD -m late)
                "$CM_TEST_REAL_GIT" -C "$2" update-ref refs/heads/late "$oid" ;;
        esac
        exit $? ;;
esac
"#,
    );
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    let (out, err) = text(&runner.stop());
    for (dir, reference) in [(main, "HEAD"), (side, "late"), (cwd, "HEAD")] {
        assert!(dir.exists(), "{out} {err}");
        assert_eq!(sh(&dir, &["log", "-1", "--format=%s", reference]), "late");
    }
    assert_eq!(err.matches("is not on origin").count(), 2, "{err}");
    assert!(err.contains("refs changed"), "{err}");
}

#[test]
fn old_logs_still_guard_attempts_after_settings_change() {
    let rig = Rig::new();
    let tree = attempt(&rig, "old");
    pass(&rig, &rig.basic(vec![]).serve());
    let old = log(&rig, "old");
    let lock = fs::File::open(&old).unwrap();
    lock.try_lock().unwrap();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("logs/build", "new-logs/build"));
    let api = finished(&rig);
    pass(&rig, &api);
    assert!(tree.exists());
    drop(lock);
    let (out, err) = pass(&rig, &api);
    assert!(!tree.exists(), "{out} {err}");
    assert_eq!(fs::read_to_string(old).unwrap(), "original log\n");
}

fn loop_attempt(rig: &Rig) -> (String, PathBuf) {
    tool(&rig.path("bin"), "harness", "exit 1");
    let api = rig.basic(vec![lane("build", &["one"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    let claim = calls(&api, "/claims", 1).remove(0).json();
    let launch = claim["launch"].as_str().unwrap().to_owned();
    wait_for_exit(&log(rig, &launch));
    runner.stop();
    let tree = rig.path("trees/build").join(&launch);
    assert!(tree.join(".cm/claim.json").exists());
    (launch, tree)
}

#[test]
fn a_claim_identifies_its_loop_even_without_a_setup_outcome() {
    let rig = Rig::new();
    let (launch, tree) = loop_attempt(&rig);
    fs::remove_file(rig.path(&format!("logs/build/{launch}.setup.json"))).unwrap();
    // A manual retry can reuse a launch whose old log and setup record remain.
    let api = rig.basic(vec![]).serve();
    let worker = rig
        .cmd(&api)
        .args([
            "work",
            "--lane",
            "build",
            "--launch",
            "manual",
            "--card",
            "hand",
            "--lanes",
            "lanes.toml",
            "--settings",
            "settings.toml",
            "--",
            "sh",
            "-c",
            "exit 1",
        ])
        .output()
        .unwrap();
    let manual = rig.path("trees/build/manual");
    assert!(
        manual.join(".cm/claim.json").is_file(),
        "{:?}",
        text(&worker)
    );
    fs::write(log(&rig, "manual"), "old log").unwrap();
    fs::write(
        rig.path("logs/build/manual.setup.json"),
        r#"{"setup":"ready"}"#,
    )
    .unwrap();
    let (out, err) = pass(&rig, &finished(&rig));
    assert!(!tree.exists(), "{out} {err}");
    assert!(manual.exists(), "{out} {err}");
    assert!(log(&rig, &launch).exists());
}

#[test]
fn a_resumed_worker_protects_its_clone_through_cancellation() {
    let rig = Rig::new();
    let (launch, tree) = loop_attempt(&rig);
    let base = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut claim = claimed(req, &base.base);
            claim["repeated"] = json!(true);
            return (200, claim.to_string());
        }
        if req.path.ends_with("/cards/one") {
            return (200, view("one", "cancelled").to_string());
        }
        base.answer(req)
    });
    let worker = rig
        .cmd(&api)
        .args([
            "work",
            "--lane",
            "build",
            "--launch",
            &launch,
            "--card",
            "one",
            "--worktree",
        ])
        .arg(&tree)
        .args([
            "--",
            "sh",
            "-c",
            r#"
touch "$HOME/resumed"
i=0
while [ ! -e "$HOME/finish" ] && [ "$i" -lt 600 ]; do
    sleep .05
    i=$((i + 1))
done
exit 1"#,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut worker = Runner(Some(worker));
    until(|| {
        assert!(
            worker.0.as_mut().unwrap().try_wait().unwrap().is_none(),
            "resume failed"
        );
        rig.path("home/resumed").exists().then_some(())
    });
    let (out, err) = pass(&rig, &api);
    let kept = tree.exists();
    fs::write(rig.path("home/finish"), "").unwrap();
    worker.output();
    assert!(kept, "{out} {err}");
    let (out, err) = pass(&rig, &api);
    assert!(!tree.exists(), "{out} {err}");
}

// Stop at the durable boundaries of a pass, including after the last unlink
// but before the removal line. A replacement at the launch path is unrelated.
#[test]
fn interrupted_cleanup_recovers_the_clone_and_pending_notices() {
    let rig = Rig::new();
    let root = rig.path("trees/build");
    for (id, phase) in [
        ("checking", json!("checking")),
        ("authorized", json!("removing")),
        ("partial", json!("removing")),
        ("deleted", json!("removing")),
        ("retained", json!({"kept":"uncommitted changes"})),
    ] {
        let tree = attempt(&rig, id);
        let meta = tree.metadata().unwrap();
        let staged = root.join(format!(".cm-removing-{id}"));
        let record = json!({"epoch":"demo","lane":"build","launch":id,"card":id,
            "dev":meta.dev(),"ino":meta.ino(),"phase":phase});
        fs::write(
            root.join(format!(".cm-cleanup-{id}.json")),
            record.to_string(),
        )
        .unwrap();
        if id == "retained" {
            // The edit was recovered before the next pass could print the notice.
            continue;
        }
        fs::rename(&tree, &staged).unwrap();
        match id {
            "authorized" => {
                // A process inside the clone outlived the interrupted pass.
                fs::write(staged.join("source"), "late edit").unwrap();
            }
            "partial" => {
                fs::remove_file(staged.join(".cm/claim.json")).unwrap();
                fs::remove_file(staged.join("source")).unwrap();
            }
            "deleted" => {
                fs::remove_dir_all(&staged).unwrap();
                create(&tree);
                fs::write(tree.join("manual"), "leave alone").unwrap();
            }
            _ => {}
        }
    }
    let api = finished(&rig);
    let (out, err) = pass(&rig, &api);
    for id in ["checking", "partial", "deleted", "retained"] {
        assert!(
            !root.join(format!(".cm-removing-{id}")).exists(),
            "{id} {out} {err}"
        );
        assert!(!root.join(format!(".cm-cleanup-{id}.json")).exists());
        assert!(log(&rig, id).is_file());
        assert_eq!(
            out.matches(&format!("removed lane=build launch={id} card={id}"))
                .count(),
            1,
            "{out} {err}"
        );
    }
    assert!(root.join("deleted/manual").exists());
    assert!(!out.contains("launch=authorized"), "{out}");
    assert_eq!(
        fs::read_to_string(root.join("authorized/source")).unwrap(),
        "late edit"
    );
    assert!(
        err.contains("launch=authorized card=authorized: uncommitted changes"),
        "{err}"
    );
    assert_eq!(
        err.matches("kept lane=build launch=retained card=retained")
            .count(),
        1,
        "{err}"
    );
    let (out, err) = pass(&rig, &api);
    assert!(
        !out.contains("removed") && !err.contains("kept lane="),
        "{out} {err}"
    );
}

#[test]
fn failed_removal_output_is_retried_even_after_the_clone_is_gone() {
    let rig = Rig::new();
    let tree = attempt(&rig, "lost");
    let api = finished(&rig);
    let mut runner = rig.run(&api, "60");
    drop(runner.0.as_mut().unwrap().stdout.take());
    let stopped = until(|| {
        let exited = runner.0.as_mut().unwrap().try_wait().unwrap().is_some();
        (exited || !requests(&api, "/health").is_empty()).then_some(exited)
    });
    let (_, err) = text(&if stopped {
        runner.output()
    } else {
        runner.stop()
    });
    assert!(!tree.exists(), "{err}");
    let (out, err) = pass(&rig, &api);
    assert_eq!(
        out.trim(),
        "removed lane=build launch=lost card=lost",
        "{err}"
    );
    assert!(pass(&rig, &api).0.is_empty());
}

#[test]
fn an_empty_notice_does_not_suppress_a_warning_after_restart() {
    let rig = Rig::new();
    let tree = attempt(&rig, "pending");
    fs::write(tree.join(".cm/unsent.json"), "pending").unwrap();
    fs::write(tree.join(".cm/cleanup-notified"), "").unwrap();
    let api = finished(&rig);
    let (_, err) = pass(&rig, &api);
    assert!(
        err.contains("kept lane=build launch=pending card=pending: unsent report"),
        "{err}"
    );
    assert!(!pass(&rig, &api).1.contains("kept lane="));
}

// A rename doesn't invalidate a process's cwd. On the old path through cleanup,
// let the process write only after the last show-ref has produced its answer.
// If cleanup defers to the occupant, let it write once the pass has moved on.
fn writer_inside(change: &str) {
    let rig = Rig::new();
    let tree = attempt(&rig, change);
    let home = rig.path("home");
    let write = r#"
touch "$HOME/inside"
while [ ! -f "$HOME/write" ]; do sleep .02; done
case "$1" in
    head) git -c user.name=t -c user.email=t@example.invalid commit -qm late --allow-empty ;;
    side) git -c user.name=t -c user.email=t@example.invalid commit-tree 'HEAD^{tree}' -p HEAD -m late > .git/refs/heads/late ;;
    edit) echo late > source ;;
    report) echo late > .cm/unsent.json ;;
esac
touch "$HOME/written"
"#;
    let writer = Command::new("sh")
        .current_dir(&tree)
        .env("HOME", &home)
        .args(["-ec", write, "writer", change])
        .spawn()
        .unwrap();
    let writer = Runner(Some(writer));
    until(|| home.join("inside").exists().then_some(()));
    let api = finished(&rig);
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" show-ref --head "*)
        "$CM_TEST_REAL_GIT" "$@" || exit 1
        if [ -e "$HOME/seen" ]; then
            touch "$HOME/write"
            i=0
            while [ ! -e "$HOME/written" ] && [ "$i" -lt 500 ]; do
                sleep .02
                i=$((i+1))
            done
        fi
        touch "$HOME/seen"
        exit 0 ;;
esac
"#,
    );
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    fs::write(home.join("write"), "").unwrap();
    writer.finish();
    let (out, err) = text(&runner.stop());
    assert!(
        tree.is_dir() && !out.contains("removed"),
        "{change}: {out} {err}"
    );
    match change {
        "head" | "side" => {
            let tip = if change == "head" { "HEAD" } else { "late" };
            assert_eq!(sh(&tree, &["log", "-1", "--format=%s", tip]), "late");
        }
        _ => {
            let path = if change == "edit" {
                "source"
            } else {
                ".cm/unsent.json"
            };
            assert_eq!(fs::read_to_string(tree.join(path)).unwrap(), "late\n");
        }
    }
}

#[test]
fn a_writer_inside_can_keep_a_late_head_commit() {
    writer_inside("head");
}

#[test]
fn a_writer_inside_can_keep_a_late_side_commit() {
    writer_inside("side");
}

#[test]
fn a_writer_inside_can_keep_a_late_edit() {
    writer_inside("edit");
}

#[test]
fn a_writer_inside_can_keep_a_late_report() {
    writer_inside("report");
}

#[test]
fn open_files_and_failed_occupancy_checks_defer_cleanup() {
    let rig = Rig::new();
    let tree = attempt(&rig, "open");
    let api = finished(&rig);
    let file = fs::File::options()
        .write(true)
        .open(tree.join("source"))
        .unwrap();
    pass(&rig, &api);
    assert!(tree.exists());
    drop(file);
    tool(
        &rig.path("bin"),
        "lsof",
        "echo 'incomplete probe' >&2; exit 1",
    );
    let (_, err) = pass(&rig, &api);
    assert!(tree.exists() && err.contains("incomplete probe"), "{err}");
    tool(&rig.path("bin"), "lsof", "exit 0");
    pass(&rig, &api);
    assert!(tree.exists());
    fs::remove_file(rig.path("bin/lsof")).unwrap();
    let (out, err) = pass(&rig, &api);
    assert!(!tree.exists(), "{out} {err}");
}

fn replay_first_claim(path: &'static str) {
    let rig = Rig::new();
    if path != "ordinary" {
        repositories::settings(&rig, &format!("\"o/r\" = {:?}", rig.path("origin.git")));
    }
    let base = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let api = StandIn::start_with(move |req, _| {
        if req.path.ends_with("/claims") {
            if path == "mapped" {
                let mut target = repositories::target("one", "o/r");
                target["base"] = json!({"from":"preflight", "commit":base.base});
                return Reply::Answer(
                    200,
                    repositories::reply("one", "work", Some(target), None).to_string(),
                );
            }
            if req.json().get("base").is_none() {
                return Reply::Answer(409, problem("no_base", "needs a base"));
            }
            return Reply::Disconnect;
        }
        base.answer(req).into()
    });
    let mut cmd = if path == "mapped" {
        // Stop this test's worker just after Git created the mapped clone.
        rig.git_wrapper(
            &api,
            r#"
case " $* " in
    *" clone "*) "$CM_TEST_REAL_GIT" "$@" || exit 1; kill -KILL "$PPID"; exit 0 ;;
esac
"#,
        )
    } else {
        rig.cmd(&api)
    };
    cmd.env("CM_PATIENCE_SECONDS", "0");
    let runner = rig.run_with(cmd, "60");
    let request = calls(&api, "/claims", if path == "fallback" { 2 } else { 1 })
        .remove(0)
        .json();
    let launch = request["launch"].as_str().unwrap();
    wait_for_exit(&log(&rig, launch));
    runner.stop();
    if path == "mapped" {
        fs::remove_file(rig.path("bin/git")).unwrap();
    }
    let tree = rig.path("trees/build").join(launch);
    let inode = tree.metadata().unwrap().ino();
    assert!(!tree.join(".cm/claim.json").exists());
    let base = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut claim = claimed(req, &base.base);
            if path == "mapped" {
                claim["target"]["base"]["from"] = json!("preflight");
            }
            claim["repeated"] = json!(true);
            return (200, claim.to_string());
        }
        base.answer(req)
    });
    let worker = rig
        .cmd(&api)
        .args([
            "work",
            "--lane",
            "build",
            "--launch",
            launch,
            "--card",
            "one",
            "--worktree",
        ])
        .arg(&tree)
        .args(["--", "sh", "-c", "exit 1"])
        .output()
        .unwrap();
    assert_eq!(requests(&api, "/release").len(), 1, "{:?}", text(&worker));
    assert!(tree.join(".cm/claim.json").exists(), "{:?}", text(&worker));
    assert_eq!(tree.metadata().unwrap().ino(), inode);
    let (out, err) = pass(&rig, &finished(&rig));
    assert!(!tree.exists(), "{path}: {out} {err}");
    assert!(log(&rig, launch).is_file());
}

#[test]
fn replay_after_a_lost_claim_reply_keeps_loop_ownership() {
    replay_first_claim("ordinary");
}

#[test]
fn replay_after_no_base_keeps_loop_ownership() {
    replay_first_claim("fallback");
}

#[test]
fn replay_after_a_mapped_clone_keeps_loop_ownership() {
    replay_first_claim("mapped");
}
