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
