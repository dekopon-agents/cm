use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

fn scene() -> Rig {
    let rig = Rig::new();
    commit(
        &rig.path("work"),
        &[(".gitignore", "target/\ncache/\n*.json\n*.md\n.cm/\n")],
        "Ignore scratch",
    );
    rig
}

fn clone_at(rig: &Rig, tree: &Path) {
    create(tree.parent().unwrap());
    sh(
        &rig.path("work"),
        &[
            "clone",
            "-q",
            rig.path("origin.git").to_str().unwrap(),
            tree.to_str().unwrap(),
        ],
    );
    sh(tree, &["config", "user.email", "t@example.invalid"]);
    sh(tree, &["config", "user.name", "t"]);
    create(&tree.join("cache"));
    fs::write(tree.join("cache/output"), "scratch").unwrap();
}

fn claim_clone(rig: &Rig, service: &mut Api, lane: &str, name: &str) -> PathBuf {
    let tree = rig.path(&format!("trees/{lane}/{name}"));
    clone_at(rig, &tree);
    let logs = rig.path(&format!("logs/{lane}"));
    create(&logs);
    let seq = service.events.len() as u64 + 1;
    let mut start = start_event(seq, lane, rig.now);
    start["launch"] = json!(name);
    service.events.extend([
        start,
        claim_event(seq + 1, lane, rig.now, &json!(name), name, 1),
    ]);
    create(&tree.join(".cm"));
    let claim = json!({
        "epoch": "demo", "lane": lane, "launch": if name == "stale" { "other" } else { name },
        "reap": ["target"], "tip": service.base, "direct": false, "card": name,
        "claim": format!("claim-{name}"), "card_kind": "work", "generation": 1, "pins": [],
        "target": {"repository":"o/r", "branch":format!("card/demo/{name}")}
    });
    fs::write(tree.join(".cm/claim.json"), claim.to_string()).unwrap();
    fs::write(tree.join(".cm/packet.md"), "packet").unwrap();
    fs::write(logs.join(format!("{name}.log")), "log").unwrap();
    tree
}

fn serve(service: Api) -> StandIn {
    let reads = RefCell::new(BTreeMap::new());
    StandIn::start(move |req, _| {
        if let Some(name) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            let mut view = expired_view(&json!(name), 1);
            view["line"]["card"] = json!(name);
            view["line"]["lane"] = json!("build");
            let mut reads = reads.borrow_mut();
            let count = reads.entry(name.to_owned()).or_insert(0);
            *count += 1;
            let state = match name {
                "later" if *count == 1 => "submitted",
                _ => name,
            };
            view["line"]["state"] = json!(match state {
                "submitted" | "cancelled" => state,
                _ => "shipped",
            });
            view["detail"]["standing"] = match state {
                "judged" => json!({"kind": "judged", "verdict": "accept"}),
                "cancelled" => json!({"kind": "cancelled"}),
                "submitted" => {
                    json!({"kind": "submitted", "stage": 1, "submission": {"adopts": []}})
                }
                "unreadable" => return (404, problem("no_path", "no card")),
                "done" => json!({"kind": "done", "submission": {"adopts": []}}),
                _ => json!({"kind": "forced", "submission": {"adopts": []}}),
            };
            if name == "restored" {
                view["lineage"] = json!("other");
            }
            return (200, view.to_string());
        }
        if req.path.ends_with("/claims") {
            let mut claim = claimed(req, &service.base);
            claim["generation"] = json!(2);
            return (200, claim.to_string());
        }
        service.answer(req)
    })
}

fn pass(rig: &Rig, api: &StandIn, n: usize) -> String {
    let runner = rig.run(api, "60");
    calls(api, "/health", n);
    text(&runner.stop()).1
}

#[test]
fn exit_clears_ignored_files_before_retry_and_preserves_the_source() {
    let rig = scene();
    let mut service = rig.basic(vec![lane("build", &["submitted"], 1, 0)]);
    let tree = claim_clone(&rig, &mut service, "build", "submitted");
    service
        .events
        .push(release_event(4, rig.now, "submitted", 1));
    sh(&tree, &["checkout", "-qb", "card/demo/submitted"]);
    sh(&tree, &["commit", "--allow-empty", "-qm", "local"]);
    let head = sh(&tree, &["rev-parse", "HEAD"]);
    fs::write(tree.join("source"), "edited").unwrap();
    fs::write(tree.join("draft"), "pending").unwrap();
    for file in [
        "target/log",
        "nested/target/output",
        ".cm/scratch/target/debug",
        "notes.md",
    ] {
        let path = tree.join(file);
        create(path.parent().unwrap());
        fs::write(&path, "scratch").unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o444)).unwrap();
    }
    let api = serve(service);
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    for gone in [
        "cache",
        "target",
        "nested/target",
        ".cm/scratch/target",
        "notes.md",
    ] {
        assert!(!tree.join(gone).exists(), "{gone}: {stderr}");
    }
    assert!(tree.join(".cm/claim.json").exists());
    assert_eq!(
        fs::read_to_string(tree.join(".cm/packet.md")).unwrap(),
        "packet"
    );
    let launch = requests(&api, "/claims")[0].json()["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    let retry = rig.path("trees/build").join(launch);
    assert_eq!(sh(&retry, &["rev-parse", "HEAD^"]), head);
    for path in [&tree, &retry] {
        assert_eq!(fs::read_to_string(path.join("source")).unwrap(), "edited");
        assert_eq!(fs::read_to_string(path.join("draft")).unwrap(), "pending");
    }
}

#[test]
fn only_finished_clean_clones_disappear_and_kept_work_is_logged_once() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = |name: &str| rig.path("trees/build").join(name);
    let gone = ["done", "judged", "forced", "cancelled", "later"];
    let kept = [
        "edit",
        "untracked",
        "commit",
        "offline",
        "hidden",
        "side",
        "detached",
        "restored",
        "unreadable",
    ];
    for name in gone.into_iter().chain(kept) {
        claim_clone(&rig, &mut service, "build", name);
    }
    fs::write(tree("edit/source"), "changed").unwrap();
    fs::write(tree("untracked/extra"), "new").unwrap();
    sh(
        &tree("hidden"),
        &["update-index", "--assume-unchanged", "source"],
    );
    fs::write(tree("hidden/source"), "hidden").unwrap();
    sh(
        &tree("offline"),
        &["remote", "set-url", "origin", "../missing"],
    );
    sh(&tree("side"), &["checkout", "-qb", "side"]);
    sh(&tree("detached"), &["checkout", "-q", "--detach"]);
    for name in ["commit", "side", "detached"] {
        sh(
            &tree(name),
            &["commit", "--allow-empty", "-qm", "only here"],
        );
    }
    sh(&tree("side"), &["checkout", "-q", "main"]);
    // A stale tracking ref cannot vouch for an unpushed commit.
    sh(
        &tree("commit"),
        &["update-ref", "refs/remotes/origin/main", "HEAD"],
    );
    commit(&rig.path("work"), &[("new", "advanced")], "Advance origin");
    let api = serve(service);
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    assert!(tree("later/.git").exists());
    assert!(!tree("later/cache").exists());
    calls(&api, "/health", 3);
    let stderr = text(&runner.stop()).1;
    for name in gone {
        assert_eq!(
            fs::read_dir(tree(name)).unwrap().count(),
            1,
            "{name}: {stderr}"
        );
        assert!(tree(name).join(".cm/claim.json").is_file());
        assert!(tree(name).join(".cm/packet.md").is_file());
    }
    for name in kept {
        assert!(!tree(name).join("cache").exists(), "{name}: {stderr}");
        assert!(tree(name).join(".git").is_dir(), "{name}: {stderr}");
        assert!(tree(name).join("source").is_file());
    }
    assert_eq!(fs::read_to_string(tree("edit/source")).unwrap(), "changed");
    assert_eq!(fs::read_to_string(tree("untracked/extra")).unwrap(), "new");
    assert_eq!(
        sh(&tree("commit"), &["log", "-1", "--format=%s"]),
        "only here"
    );
    for (name, reason) in [
        ("edit", "uncommitted"),
        ("untracked", "untracked files"),
        ("commit", "not on origin"),
        ("offline", "ls-remote"),
    ] {
        let lines: Vec<_> = stderr
            .lines()
            .filter(|l| l.contains(&format!("keeping trees/build/{name}:")))
            .collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        assert!(lines[0].contains(reason), "{stderr}");
    }
    assert_eq!(requests(&api, "/cards/later").len(), 2);
}

#[test]
fn only_owned_unlocked_launches_are_cleaned_even_after_restart() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let settings =
        fs::read_to_string(rig.path("settings.toml")).unwrap() + &rig.lane_settings("ship", "");
    rig.settings(&settings);
    let mut kept = vec![claim_clone(&rig, &mut service, "ship", "shipping")];
    for name in ["stale", "missing", "no-log", "linked"] {
        kept.push(claim_clone(&rig, &mut service, "build", name));
    }
    fs::remove_file(rig.path("trees/build/missing/.cm/claim.json")).unwrap();
    fs::remove_file(rig.path("logs/build/no-log.log")).unwrap();
    let linked = rig.path("trees/build/linked");
    fs::rename(&linked, rig.path("outside")).unwrap();
    symlink(rig.path("outside"), &linked).unwrap();
    let tree = claim_clone(&rig, &mut service, "build", "cancelled");
    let original = rig.path("logs/build/cancelled.log");
    let lock = fs::File::open(&original).unwrap();
    lock.try_lock().unwrap();
    let api = serve(service);
    pass(&rig, &api, 1);
    rig.settings(&settings.replace("logs/build", "logs/new"));
    create(&rig.path("logs/new"));
    let copy = rig.path("logs/new/cancelled.log");
    fs::copy(&original, &copy).unwrap();
    pass(&rig, &api, 2);
    assert!(tree.join("cache/output").is_file());
    drop(lock);
    fs::remove_file(copy).unwrap();
    pass(&rig, &api, 3);
    assert!(!tree.join(".git").exists());
    for tree in kept {
        assert!(tree.join("cache/output").is_file(), "{}", tree.display());
        assert!(tree.join(".git").is_dir());
    }
}

#[test]
fn nested_checkouts_survive_both_steps_and_links_are_not_followed() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "done");
    let nested = tree.join("target/doc/deep/checkout");
    clone_at(&rig, &nested);
    let linked = tree.join("target/linked");
    sh(
        &rig.path("work"),
        &["worktree", "add", "-qd", linked.to_str().unwrap(), "HEAD"],
    );
    fs::write(linked.join("draft"), "edit").unwrap();
    symlink(&nested, tree.join("cache/link")).unwrap();
    let broken = claim_clone(&rig, &mut service, "build", "broken");
    fs::write(broken.join("cache/.git"), "gitdir: missing").unwrap();
    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    assert!(nested.join("cache/output").is_file(), "{stderr}");
    assert_eq!(fs::read_to_string(linked.join("draft")).unwrap(), "edit");
    assert!(!tree.join("cache").exists());
    assert!(broken.join("cache/output").is_file());
    assert!(stderr.contains("keeping trees/build/broken:"), "{stderr}");
}

#[test]
fn cleanup_holds_the_log_and_refuses_a_replacement_during_the_origin_check() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "done");
    let replacement = rig.path("replacement");
    clone_at(&rig, &replacement);
    create(&replacement.join(".cm"));
    fs::copy(
        tree.join(".cm/claim.json"),
        replacement.join(".cm/claim.json"),
    )
    .unwrap();
    let api = serve(service);
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" ls-remote "*)
        touch "$HOME/checking"
        while [ ! -f "$HOME/continue" ] && [ -d "$HOME" ]; do sleep .05; done ;;
esac
"#,
    );
    let runner = rig.run_with(command, "60");
    until(|| rig.path("home/checking").is_file().then_some(()));
    let log = fs::File::open(rig.path("logs/build/done.log")).unwrap();
    let locked = log.try_lock();
    fs::rename(&tree, rig.path("saved")).unwrap();
    fs::rename(replacement, &tree).unwrap();
    fs::write(rig.path("home/continue"), "").unwrap();
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert!(matches!(locked, Err(fs::TryLockError::WouldBlock)));
    assert!(tree.join("cache/output").is_file(), "{stderr}");
    assert!(stderr.contains("was replaced"), "{stderr}");
}

#[test]
fn adjudicator_clones_wait_for_the_log_then_the_card() {
    let rig = scene();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!(
        "{settings}\n[adjudicate]\nlogs = 'logs/judge'\nsessions = 'sessions'\n"
    ));
    let logs = rig.path("logs/judge");
    create(&logs);
    for name in ["later", "no-log", "no-record", "other"] {
        let session = rig.path("sessions").join(name);
        clone_at(&rig, &session.join("one"));
        if name != "no-log" {
            fs::write(logs.join(format!("{name}.log")), "log").unwrap();
        }
        if name != "no-record" {
            let epoch = if name == "other" { "elsewhere" } else { "demo" };
            let record = json!({"epoch":epoch, "card":name, "opened":1, "at":rig.now});
            fs::write(logs.join(format!("{name}.yield.json")), record.to_string()).unwrap();
        }
    }
    let session = rig.path("sessions/later");
    create(&session.join(".cm"));
    fs::write(session.join(".cm/packet.md"), "packet").unwrap();
    fs::write(session.join("notes.md"), "notes").unwrap();
    clone_at(&rig, &session.join("group/two"));
    clone_at(&rig, &session.join("dirty"));
    fs::write(session.join("dirty/source"), "edit").unwrap();
    clone_at(&rig, &session.join("outer"));
    clone_at(&rig, &session.join("outer/cache/deep/inner"));
    symlink(rig.path("sessions/no-record"), session.join("link")).unwrap();
    let lock = fs::File::open(logs.join("later.log")).unwrap();
    lock.try_lock().unwrap();
    let api = serve(rig.basic(vec![]));
    pass(&rig, &api, 1);
    assert!(session.join("one/cache/output").is_file());
    drop(lock);
    pass(&rig, &api, 2);
    for name in ["one", "group/two", "dirty", "outer"] {
        assert!(session.join(name).join(".git").is_dir());
        assert!(!session.join(name).join("cache/output").exists());
    }
    pass(&rig, &api, 3);
    for name in ["one", "group/two"] {
        assert!(!session.join(name).exists());
    }
    assert!(
        session
            .join("outer/cache/deep/inner/cache/output")
            .is_file()
    );
    assert_eq!(
        fs::read_to_string(session.join("dirty/source")).unwrap(),
        "edit"
    );
    assert!(session.join(".cm/packet.md").is_file());
    assert!(session.join("notes.md").is_file());
    assert!(logs.join("later.yield.json").is_file());
    assert_eq!(requests(&api, "/cards/later").len(), 2);
    for name in ["no-log", "no-record", "other"] {
        assert!(
            rig.path("sessions")
                .join(name)
                .join("one/cache/output")
                .exists()
        );
    }
}
