use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

fn claim_clone(rig: &Rig, service: &mut Api, lane: &str, name: &str) -> PathBuf {
    let tree = rig.path(&format!("trees/{lane}/{name}"));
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
        "reap": [], "tip": service.base, "direct": false, "card": name,
        "claim": format!("claim-{name}"), "card_kind": "work", "generation": 1, "pins": []
    });
    fs::write(tree.join(".cm/claim.json"), claim.to_string()).unwrap();
    fs::write(logs.join(format!("{name}.log")), "log").unwrap();
    tree
}

fn clones(rig: &Rig, service: &mut Api, names: impl IntoIterator<Item = &'static str>) {
    for name in names {
        let build = claim_clone(rig, service, "build", name).join("target/debug");
        create(&build.join(".fingerprint"));
        create(&build.join("deps"));
        fs::write(build.join("deps/object"), "build").unwrap();
    }
}

fn serve(service: Api) -> StandIn {
    StandIn::start(move |req, _| {
        if let Some(name) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            let mut view = expired_view(&json!(name), 1);
            view["line"]["card"] = json!(name);
            view["line"]["lane"] = json!("build");
            view["line"]["state"] = json!(match name {
                "submitted" | "cancelled" => name,
                _ => "shipped",
            });
            view["detail"]["standing"] = match name {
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
        service.answer(req)
    })
}

fn pass(rig: &Rig, api: &StandIn, n: usize) -> String {
    let runner = rig.run(api, "60");
    calls(api, "/health", n);
    text(&runner.stop()).1
}

#[test]
fn only_finished_clones_lose_debug_after_the_worker_exits() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let tree = |name: &str| rig.path(&format!("trees/build/{name}"));
    let log = |name: &str| rig.path(&format!("logs/build/{name}.log"));
    create(&rig.path("trees/build"));
    fs::rename(rig.path("work"), tree("done")).unwrap();
    let head = commit(
        &tree("done"),
        &[("target/debug/tracked", "discard")],
        "local",
    );
    fs::write(tree("done/source"), "dirty").unwrap();
    fs::write(tree("done/untracked"), "keep").unwrap();
    create(&tree("done/target/release"));
    fs::write(tree("done/target/release/binary"), "keep").unwrap();

    let finished = ["done", "judged", "forced", "cancelled"];
    let kept = [
        "submitted",
        "locked",
        "stale",
        "linked",
        "link",
        "unreadable",
        "restored",
        "no-log",
    ];
    clones(&rig, &mut service, finished.into_iter().chain(kept));
    service
        .events
        .push(json!({"seq": service.events.len() + 1, "at": rig.now,
        "actor": "worker", "verb": "submit", "event": {"verb": "submit", "card": "submitted",
        "generation": 1, "revision": {"kind": "commit", "commit": service.base}, "adopts": []}}));
    fs::remove_file(log("no-log")).unwrap();
    fs::rename(tree("link/target/debug"), rig.path("cache")).unwrap();
    symlink(rig.path("cache"), tree("link/target/debug")).unwrap();
    fs::rename(tree("linked/target"), rig.path("outside")).unwrap();
    symlink(rig.path("outside"), tree("linked/target")).unwrap();
    symlink(rig.path("outside"), tree("done/target/debug/link")).unwrap();
    let lock = fs::File::open(log("locked")).unwrap();
    lock.try_lock().unwrap();

    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    assert!(rig.path("cache/deps/object").exists());
    for name in finished {
        assert!(
            !tree(name).join("target/debug").exists(),
            "{name}: {stderr}"
        );
        assert!(tree(name).join(".cm/claim.json").exists());
        assert_eq!(fs::read_to_string(log(name)).unwrap(), "log");
    }
    assert_eq!(sh(&tree("done"), &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read_to_string(tree("done/source")).unwrap(), "dirty");
    for path in ["untracked", "target/release/binary"] {
        assert_eq!(fs::read_to_string(tree("done").join(path)).unwrap(), "keep");
    }
    for name in kept {
        assert!(
            tree(name).join("target/debug/deps/object").exists(),
            "{name}"
        );
    }
    drop(lock);
    pass(&rig, &api, 2);
    assert!(!tree("locked/target/debug").exists());
    assert_eq!(requests(&api, "/cards/done").len(), 1);
}

#[test]
fn finished_clones_reclaim_builds_and_keep_the_work() {
    for lane in ["build", "merge"] {
        let rig = Rig::new();
        rig.configure(&[(lane, "codex-exec", "model-a", "high")]);
        let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
        rig.settings(&format!("{settings}\n[repositories]\n"));
        let mut service = rig.basic(vec![]);
        let work = rig.path("work");
        let head = commit(
            &work,
            &[(".gitignore", "/examples/providers/*/target/\n")],
            "local",
        );
        fs::write(work.join("Cargo.toml"), "outside").unwrap();
        create(&work.join("target/release/.fingerprint"));
        let builds = [
            "target/release",
            "target/doc",
            "target/optimized/target/debug",
            "target/merge-checks/base/target/custom",
            "examples/providers/one/target/release",
            "examples/providers/one/target/copy/target/debug",
        ];
        let triple = "target/wasm32-unknown-unknown";
        let kept = [
            "source",
            "untracked",
            "target/tests.log",
            "target/optimized/Cargo.toml",
            "target/optimized/.git/config",
            "target/merge-checks/base/Cargo.toml",
            "examples/providers/one/Cargo.toml",
            "examples/providers/one/target/copy/Cargo.toml",
            "examples/providers/two/target/debug/.fingerprint/keep",
            "other/Cargo.toml",
            "other/target/debug/.fingerprint/keep",
            "target/no-manifest/target/debug/.fingerprint/keep",
            "target/one/two/three/Cargo.toml",
            "target/one/two/three/target/debug/.fingerprint/keep",
            "target/unmarked/binary",
            "target/plain/.fingerprint",
        ];
        for name in ["done", "submitted", "locked"] {
            let tree = rig.path(&format!("trees/{lane}/{name}"));
            create(tree.parent().unwrap());
            sh(&work, &["clone", "-q", ".", tree.to_str().unwrap()]);
            claim_clone(&rig, &mut service, lane, name);
            for path in kept {
                let file = tree.join(path);
                create(file.parent().unwrap());
                fs::write(file, "keep").unwrap();
            }
            for build in builds {
                let folder = tree.join(build);
                if build == "target/doc" {
                    create(&folder);
                } else {
                    create(&folder.join(".fingerprint"));
                }
                fs::write(folder.join("output"), "build").unwrap();
            }
            create(&tree.join(triple).join("release/.fingerprint"));
            symlink(rig.path("work"), tree.join("target/optimized/link")).unwrap();
            symlink(
                tree.join("target/release/.fingerprint"),
                tree.join("target/unmarked/.fingerprint"),
            )
            .unwrap();
        }
        let lock = fs::File::open(rig.path(&format!("logs/{lane}/locked.log"))).unwrap();
        lock.try_lock().unwrap();
        let api = serve(service);
        let stderr = pass(&rig, &api, 1);
        for name in ["done", "submitted", "locked"] {
            let tree = rig.path(&format!("trees/{lane}/{name}"));
            for path in builds.into_iter().chain([triple]) {
                assert_eq!(
                    tree.join(path).exists(),
                    name != "done",
                    "{lane} {name} {path}: {stderr}"
                );
            }
            for path in kept {
                assert_eq!(fs::read_to_string(tree.join(path)).unwrap(), "keep");
            }
            assert_eq!(sh(&tree, &["rev-parse", "HEAD"]), head);
            assert!(tree.join("target/optimized/link").is_symlink());
        }
        assert!(work.join("target/release/.fingerprint").is_dir());
        drop(lock);
        pass(&rig, &api, 2);
        assert_eq!(requests(&api, "/cards/done").len(), 1);
        assert_eq!(requests(&api, "/cards/submitted").len(), 2);
        assert_eq!(requests(&api, "/cards/locked").len(), 1);
        assert!(
            !rig.path(&format!("trees/{lane}/locked/target/doc"))
                .exists()
        );
    }
}

#[test]
fn ignored_provider_build_does_not_need_a_root_target() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let tree = rig.path("trees/build/done");
    create(tree.parent().unwrap());
    fs::rename(rig.path("work"), &tree).unwrap();
    claim_clone(&rig, &mut service, "build", "done");
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&(settings + &rig.lane_settings("ship", "")));
    let ship = claim_clone(&rig, &mut service, "ship", "shipping").join("target/doc");
    create(&ship);
    let provider = tree.join("examples/providers/one");
    let release = provider.join("target/release");
    create(&release.join(".fingerprint"));
    fs::write(provider.join("Cargo.toml"), "").unwrap();
    fs::write(provider.join(".gitignore"), "/target/\n").unwrap();
    let api = serve(service);
    pass(&rig, &api, 1);
    assert!(!release.exists());
    assert!(ship.is_dir());
    assert!(requests(&api, "/cards/shipping").is_empty());
    pass(&rig, &api, 2);
    assert_eq!(requests(&api, "/cards/done").len(), 1);
}

#[test]
fn interrupted_removal_retries_in_place_on_the_next_pass() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let build = claim_clone(&rig, &mut service, "build", "retry").join("target/custom");
    create(&build.join(".fingerprint"));
    create(&build.join("deps"));
    fs::write(build.join("deps/object"), "build").unwrap();
    let deps = build.join("deps");
    let api = serve(service);

    fs::set_permissions(&deps, fs::Permissions::from_mode(0o555)).unwrap();
    let stderr = pass(&rig, &api, 1);
    assert!(stderr.contains("cannot clear builds"), "{stderr}");
    assert!(build.join("deps/object").exists());

    // Simulate the removal order where the Cargo marker went first.
    if build.join(".fingerprint").exists() {
        fs::remove_dir(build.join(".fingerprint")).unwrap();
    }
    fs::set_permissions(&deps, fs::Permissions::from_mode(0o755)).unwrap();
    let saved = rig.path("saved");
    fs::rename(&build, &saved).unwrap();
    create(&build);
    fs::write(build.join("notes"), "keep").unwrap();
    pass(&rig, &api, 2);
    assert_eq!(fs::read_to_string(build.join("notes")).unwrap(), "keep");
    assert_eq!(requests(&api, "/cards/retry").len(), 1);

    fs::rename(&build, rig.path("replacement")).unwrap();
    fs::rename(saved, &build).unwrap();
    pass(&rig, &api, 3);
    assert!(!build.exists());
    pass(&rig, &api, 4);
    assert_eq!(requests(&api, "/cards/retry").len(), 2);
}

#[test]
fn cleanup_checks_the_original_launch_log_after_a_restart() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    clones(&rig, &mut service, ["cancelled"]);
    let original = rig.path("logs/build/cancelled.log");
    let debug = rig.path("trees/build/cancelled/target/debug");
    let lock = fs::File::open(&original).unwrap();
    lock.try_lock().unwrap();
    let api = serve(service);
    pass(&rig, &api, 1);

    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&settings.replace("logs/build", "logs/new"));
    create(&rig.path("logs/new"));
    let copy = rig.path("logs/new/cancelled.log");
    fs::copy(&original, &copy).unwrap();
    pass(&rig, &api, 2);
    assert!(debug.join("deps/object").exists());
    drop(lock);
    fs::remove_file(copy).unwrap();
    pass(&rig, &api, 3);
    assert!(!debug.exists());
}
