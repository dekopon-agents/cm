use super::*;
use std::os::unix::fs::symlink;

const BUILD: &str = r#"
cat > packet-seen
printf '/target/\n' > .gitignore
git add .gitignore
git commit -qm local
echo edited > source
mkdir -p target/debug/deps
touch target/debug/deps/artifact
echo artifact > target/output
touch worker-ready
for i in $(seq 1 600); do
    test -e "$HOME/hold-worker" || break
    sleep .05
done
printf '{"ask":"finished"}' > .cm/result.json
"#;

fn fixture(rig: &Rig, cards: &[&str]) -> StandIn {
    tool(&rig.path("bin"), "harness", BUILD);
    tool(&rig.path("bin"), "pgrep", "exit 1");
    let api = rig.basic(vec![lane("build", cards, cards.len() as u32, 0)]);
    let now = rig.now;
    let log = RefCell::new(api.events.clone());
    let home = rig.path("home");
    let logs = rig.path("logs/build");
    let busy = RefCell::new(None);
    StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        if path.ends_with("/starts") && home.join("lock-next").exists() {
            fs::remove_file(home.join("lock-next")).unwrap();
            create(&logs);
            let body = req.json();
            let launch = body["launch"].as_str().unwrap();
            let file = fs::File::create(logs.join(format!("{launch}.log"))).unwrap();
            file.try_lock().unwrap();
            *busy.borrow_mut() = Some(file);
        }
        if path.ends_with("/asks") {
            busy.borrow_mut().take();
        }
        if path.ends_with("/claims") {
            let body = req.json();
            let mut entries = log.borrow_mut();
            let seq = entries.len() as u64 + 1;
            let mut start = start_event(seq, "build", now);
            start["launch"] = body["launch"].clone();
            entries.push(start);
            entries.push(claim_event(
                seq + 1,
                "build",
                now,
                &body["launch"],
                body["card"].as_str().unwrap(),
                1,
            ));
            if body["base"].is_null() {
                let card = body["card"].as_str().unwrap();
                let mut target = repositories::target(card, "o/r");
                target["base"] = json!({"from": "preflight", "commit": api.base});
                return (
                    200,
                    repositories::reply(card, "work", Some(target), None).to_string(),
                );
            }
        }
        if path == EVENTS {
            return (
                200,
                json!({"lineage":"l-1", "page":"all", "entries": *log.borrow()}).to_string(),
            );
        }
        if let Some(card) = path.strip_prefix("/v1/epochs/demo/cards/") {
            let mut view = expired_view(&json!("worker"), 4_000_000_000);
            view["line"]["lane"] = json!("build");
            view["line"]["card"] = json!(card);
            let state = fs::read_to_string(home.join(card)).unwrap_or_else(|_| "working".into());
            match state.as_str() {
                "working" => {}
                "unreadable" => return (404, problem("no_path", "unknown card")),
                "cancelled" => {
                    view["line"]["state"] = json!("cancelled");
                    view["detail"]["standing"] = json!({"kind":"cancelled"});
                }
                "shipped" | "restored" => {
                    view["line"]["state"] = json!("shipped");
                    view["detail"]["standing"] = json!({"kind":"done","submission":{"adopts":[]}});
                    if state == "restored" {
                        view["lineage"] = json!("l-2");
                    }
                }
                _ => panic!("unexpected state"),
            }
            return (200, view.to_string());
        }
        api.answer(req)
    })
}

fn clone_for(rig: &Rig, api: &StandIn, card: &str) -> (PathBuf, PathBuf) {
    let launch = until(|| {
        requests(api, "/claims")
            .into_iter()
            .find(|req| req.json()["card"] == card)
    })
    .json()["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    let tree = rig.path(&format!("trees/build/{launch}"));
    until(|| tree.join("worker-ready").exists().then_some(()));
    (tree, rig.path(&format!("logs/build/{launch}.log")))
}

#[test]
fn shipped_removes_only_target_and_live_work_survives_restart() {
    let rig = Rig::new();
    let api = fixture(&rig, &["finished", "live"]);
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 2);
    runner.stop();
    let (tree, log) = clone_for(&rig, &api, "finished");
    let (live, _) = clone_for(&rig, &api, "live");
    let head = sh(&tree, &["rev-parse", "HEAD"]);
    assert_eq!(sh(&tree, &["log", "-1", "--format=%s"]), "local");
    let claim = fs::read(tree.join(".cm/claim.json")).unwrap();
    let outside = rig.path("saved");
    create(&outside);
    fs::write(outside.join("keep"), "safe").unwrap();
    symlink(&outside, tree.join("target/link")).unwrap();
    fs::write(rig.path("home/finished"), "shipped").unwrap();
    let runner = rig.run(&api, "1");
    calls(&api, DEMAND, 3);
    let out = runner.stop();
    assert!(!tree.join("target").exists(), "{:?}", text(&out));
    assert!(tree.join(".git").is_dir());
    assert_eq!(sh(&tree, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(tree.join(".cm/claim.json")).unwrap(), claim);
    assert_eq!(fs::read_to_string(tree.join("source")).unwrap(), "edited\n");
    assert_eq!(
        fs::read_to_string(tree.join("packet-seen")).unwrap(),
        "Do the work.\n"
    );
    assert!(outside.join("keep").exists());
    assert!(log.is_file());
    assert!(live.join("target/output").is_file());
}

#[test]
fn cancellation_waits_for_worker_exit_and_a_known_card_state() {
    let rig = Rig::new();
    repositories::settings(&rig, &format!("\"o/r\" = {:?}", rig.path("origin.git")));
    let api = fixture(&rig, &["held"]);
    fs::write(rig.path("home/hold-worker"), "").unwrap();
    let runner = rig.run(&api, "1");
    let (tree, log) = clone_for(&rig, &api, "held");
    let state = rig.path("home/held");
    fs::write(&state, "cancelled").unwrap();
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 2);
    let still_running = tree.join("target/output").is_file();
    fs::write(&state, "unreadable").unwrap();
    fs::remove_file(rig.path("home/hold-worker")).unwrap();
    calls(&api, "/asks", 1);
    assert!(still_running);
    let lock = fs::File::open(&log).unwrap();
    until(|| lock.try_lock().ok());
    fs::write(&state, "cancelled").unwrap();
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 2);
    assert!(tree.join("target/output").is_file());
    fs::write(&state, "restored").unwrap();
    drop(lock);
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 2);
    assert!(tree.join("target/output").is_file());
    fs::write(&state, "unreadable").unwrap();
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 2);
    assert!(tree.join("target/output").is_file());
    let nested = tree.join("target/.git");
    create(&nested);
    fs::write(&state, "cancelled").unwrap();
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 2);
    assert!(tree.join("target/output").is_file());
    fs::rename(nested, tree.join("saved")).unwrap();
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 2);
    let out = runner.stop();
    assert!(!tree.join("target").exists(), "{:?}", text(&out));
    assert!(tree.join("source").exists());
}

#[test]
fn only_the_recorded_build_in_the_original_loop_clone_is_removed() {
    let rig = Rig::new();
    let cards = [
        "original",
        "replaced",
        "redirected",
        "changed",
        "tracked",
        "missing-log",
    ];
    let api = fixture(&rig, &cards);
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", cards.len());
    runner.stop();

    // A manual worker uses the same default path and has a real claim event.
    let manual = rig
        .cmd(&api)
        .args([
            "work",
            "--lane",
            "build",
            "--launch",
            "manual",
            "--card",
            "manual",
            "--lanes",
            "lanes.toml",
            "--settings",
            "settings.toml",
            "--",
            "harness",
        ])
        .output()
        .unwrap();
    assert!(manual.status.success(), "{:?}", text(&manual));
    let mut kept = Vec::new();
    for card in cards.into_iter().chain(["manual"]) {
        let (tree, log) = clone_for(&rig, &api, card);
        fs::write(rig.path(&format!("home/{card}")), "shipped").unwrap();
        let target = tree.join("target");
        match card {
            "original" => continue,
            "replaced" => {
                fs::rename(&target, tree.join("previous")).unwrap();
                create(&target);
                fs::write(target.join("output"), "new").unwrap();
            }
            "redirected" => {
                let saved = rig.path("saved");
                fs::rename(&tree, &saved).unwrap();
                symlink(saved, &tree).unwrap();
            }
            "changed" => {
                let claim = tree.join(".cm/claim.json");
                let mut file: Value = serde_json::from_slice(&fs::read(&claim).unwrap()).unwrap();
                file["claim"] = json!("another");
                fs::write(claim, file.to_string()).unwrap();
            }
            "tracked" => {
                sh(&tree, &["add", "-f", "target/output"]);
            }
            "missing-log" => fs::rename(&log, log.with_extension("saved")).unwrap(),
            "manual" => {
                fs::write(&log, "").unwrap();
                fs::write(log.with_extension("setup.json"), r#"{"setup":"ready"}"#).unwrap();
            }
            _ => unreachable!(),
        }
        kept.push(target);
    }
    let (original, _) = clone_for(&rig, &api, "original");
    let runner = rig.run(&api, "1");
    calls(&api, DEMAND, 3);
    let out = runner.stop();
    assert!(!original.join("target").exists(), "{:?}", text(&out));
    for target in kept {
        assert!(target.join("output").is_file(), "lost {target:?}");
    }
}

#[test]
fn a_failed_launch_lock_never_authorizes_cleanup_on_a_later_pass() {
    let rig = Rig::new();
    fs::write(rig.path("home/lock-next"), "").unwrap();
    let api = fixture(&rig, &["untracked", "recorded"]);
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 2);
    let out = runner.stop();
    assert!(text(&out).1.contains("cannot track setup worker"));
    let (unknown, log) = clone_for(&rig, &api, "untracked");
    let (recorded, _) = clone_for(&rig, &api, "recorded");
    until(|| fs::File::open(&log).unwrap().try_lock().ok());
    fs::write(rig.path("home/untracked"), "shipped").unwrap();
    fs::write(rig.path("home/recorded"), "shipped").unwrap();
    let runner = rig.run(&api, "1");
    calls(&api, DEMAND, 3);
    let out = runner.stop();
    assert!(!recorded.join("target").exists(), "{:?}", text(&out));
    assert!(unknown.join("target/output").exists());
}

fn finished_clone() -> (Rig, StandIn, PathBuf) {
    let rig = Rig::new();
    let api = fixture(&rig, &["finished"]);
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let (tree, log) = clone_for(&rig, &api, "finished");
    until(|| fs::File::open(&log).unwrap().try_lock().ok());
    assert!(log.with_extension("build.json").is_file());
    fs::write(rig.path("home/finished"), "cancelled").unwrap();
    (rig, api, tree)
}

fn next_pass(rig: &Rig, api: &StandIn) -> String {
    let count = requests(api, DEMAND).len();
    let runner = rig.run(api, "1");
    calls(api, DEMAND, count + 2);
    text(&runner.stop()).1
}

#[test]
fn tracked_target_under_another_case_keeps_unstaged_edits() {
    let (rig, api, tree) = finished_clone();
    sh(&tree, &["config", "core.ignorecase", "true"]);
    // Use an explicit index spelling even on a case-sensitive filesystem.
    let blob = sh(&tree, &["rev-parse", "HEAD:source"]);
    sh(
        &tree,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            &blob,
            "Target/edited",
        ],
    );
    assert_eq!(sh(&tree, &["ls-files", "--", "Target"]), "Target/edited");
    let edit = tree.join("target/edited");
    fs::write(&edit, "unstaged").unwrap();
    let log = next_pass(&rig, &api);
    assert_eq!(fs::read_to_string(edit).unwrap(), "unstaged", "{log}");
}

#[test]
fn a_bare_repository_inside_target_keeps_its_commit() {
    let (rig, api, tree) = finished_clone();
    let repo = tree.join("target/debug/saved.git");
    sh(&tree, &["init", "--bare", "target/debug/saved.git"]);
    let tree_id = sh(&repo, &["mktree"]);
    let commit = sh(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit-tree",
            &tree_id,
            "-m",
            "only here",
        ],
    );
    sh(&repo, &["update-ref", "refs/heads/saved", &commit]);
    next_pass(&rig, &api);
    assert_eq!(
        sh(&repo, &["rev-parse", "refs/heads/saved^{commit}"]),
        commit
    );
    assert!(tree.join("target/output").is_file());
}

#[test]
fn an_edit_staged_during_the_process_scan_survives() {
    let (rig, api, tree) = finished_clone();
    tool(
        &rig.path("bin"),
        "pgrep",
        r#"
        cd "$HOME"/../trees/build/* || exit 2
        echo staged > target/edited
        git add -f target/edited || exit 2
        echo unstaged > target/edited
        exit 1
    "#,
    );
    let log = next_pass(&rig, &api);
    assert_eq!(sh(&tree, &["show", ":target/edited"]), "staged");
    assert_eq!(
        fs::read_to_string(tree.join("target/edited")).unwrap(),
        "unstaged\n",
        "{log}"
    );
}

#[test]
fn cleanup_waits_for_builds_and_index_writers_after_worker_exit() {
    let (rig, api, tree) = finished_clone();
    let output = tree.join("target/output");
    tool(&rig.path("bin"), "pgrep", "exit 3");
    let log = next_pass(&rig, &api);
    assert!(log.contains("could not tell whether a build runs"), "{log}");
    assert!(output.exists());

    let mut build = Command::new("sleep")
        .arg("60")
        .current_dir(tree.join("target/debug"))
        .spawn()
        .unwrap();
    tool(&rig.path("bin"), "pgrep", &format!("echo {}", build.id()));
    let log = next_pass(&rig, &api);
    build.kill().unwrap();
    build.wait().unwrap();
    assert!(log.contains("cargo or rustc runs inside"), "{log}");
    assert!(output.exists());

    tool(&rig.path("bin"), "pgrep", "exit 1");
    let lock = tree.join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    let log = next_pass(&rig, &api);
    assert!(log.contains("Git index locked"), "{log}");
    assert!(output.exists());

    fs::remove_file(lock).unwrap();
    let log = next_pass(&rig, &api);
    assert!(!tree.join("target").exists(), "{log}");
}

#[test]
fn replacing_the_log_during_the_process_scan_voids_ownership() {
    let (rig, api, tree) = finished_clone();
    tool(
        &rig.path("bin"),
        "pgrep",
        r#"
        for log in "$HOME"/../logs/build/*.log; do
            mv "$log" "$log.old" && touch "$log" || exit 2
        done
        exit 1
    "#,
    );
    next_pass(&rig, &api);
    assert!(tree.join("target/output").exists());
}

#[test]
fn an_index_change_after_check_ignore_stops_cleanup() {
    let (rig, api, tree) = finished_clone();
    let command = rig.git_wrapper(
        &api,
        r#"
        case "$*" in
            *check-ignore*target*)
                "$CM_TEST_REAL_GIT" "$@" || exit 2
                cd "$2" || exit 2
                echo staged > target/edited
                "$CM_TEST_REAL_GIT" add -f target/edited || exit 2
                echo unstaged > target/edited
                exit 0 ;;
        esac
    "#,
    );
    let runner = rig.run_with(command, "1");
    calls(&api, DEMAND, 3);
    runner.stop();
    assert_eq!(sh(&tree, &["show", ":target/edited"]), "staged");
    assert_eq!(
        fs::read_to_string(tree.join("target/edited")).unwrap(),
        "unstaged\n"
    );
}
