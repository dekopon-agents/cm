use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

fn clones(rig: &Rig, service: &mut Api, names: impl IntoIterator<Item = &'static str>) {
    let tree = |name: &str| rig.path(&format!("trees/build/{name}"));
    let log = |name: &str| rig.path(&format!("logs/build/{name}.log"));
    create(&rig.path("logs/build"));
    for name in names {
        let seq = service.events.len() as u64 + 1;
        let mut start = start_event(seq, "build", rig.now);
        start["launch"] = json!(name);
        service.events.extend([
            start,
            claim_event(seq + 1, "build", rig.now, &json!(name), name, 1),
        ]);
        create(&tree(name).join(".cm"));
        let claim = json!({
            "epoch": "demo", "lane": "build", "launch": if name == "stale" { "other" } else { name },
            "reap": [], "tip": service.base, "direct": false, "card": name,
            "claim": format!("claim-{name}"), "card_kind": "work", "generation": 1, "pins": []
        });
        fs::write(tree(name).join(".cm/claim.json"), claim.to_string()).unwrap();
        fs::write(log(name), "log").unwrap();
        create(&tree(name).join("target/debug/deps"));
        fs::write(tree(name).join("target/debug/deps/object"), "build").unwrap();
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

    let finished = ["done", "judged", "forced", "cancelled", "link"];
    let kept = [
        "submitted",
        "locked",
        "stale",
        "linked",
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
        assert!(
            !tree(name).join(".cm/old-debug").exists(),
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
    assert!(!tree("locked/.cm/old-debug").exists());
    assert_eq!(requests(&api, "/cards/done").len(), 1);
}

#[test]
fn only_the_renamed_build_is_removed_on_retry() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let tree = |name: &str| rig.path(&format!("trees/build/{name}"));
    clones(
        &rig,
        &mut service,
        ["both", "alone", "file", "retry", "replaced", "other"],
    );
    for name in ["both", "alone"] {
        let old = tree(name).join(".cm/old-debug");
        create(&old);
        fs::write(old.join("work"), "keep").unwrap();
    }
    fs::rename(tree("alone/target/debug"), rig.path("unused")).unwrap();
    fs::write(tree("file/.cm/old-debug"), "keep").unwrap();

    // Stop real recursive deletes after the rename, then restart the loop.
    for name in ["retry", "replaced"] {
        fs::set_permissions(
            tree(name).join("target/debug/deps"),
            fs::Permissions::from_mode(0o555),
        )
        .unwrap();
    }
    let api = serve(service);
    pass(&rig, &api, 1);
    for name in ["retry", "replaced"] {
        let old = tree(name).join(".cm/old-debug");
        assert!(!tree(name).join("target/debug").exists());
        assert!(old.join("deps/object").exists());
        fs::set_permissions(old.join("deps"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    // A new build can appear while the previous one awaits removal. Neither
    // moving the old build to another launch nor replacing it transfers ownership.
    create(&tree("retry/target/debug"));
    let replaced = tree("replaced/.cm/old-debug");
    fs::rename(&replaced, tree("other/.cm/old-debug")).unwrap();
    create(&replaced);
    fs::write(replaced.join("work"), "keep").unwrap();
    pass(&rig, &api, 2);
    assert!(!tree("retry/.cm/old-debug").exists());
    assert!(!tree("retry/target/debug").exists());
    assert!(tree("other/.cm/old-debug/deps/object").exists());
    for name in ["both", "alone", "replaced"] {
        assert_eq!(
            fs::read_to_string(tree(name).join(".cm/old-debug/work")).unwrap(),
            "keep",
            "{name}"
        );
    }
    assert_eq!(
        fs::read_to_string(tree("file/.cm/old-debug")).unwrap(),
        "keep"
    );
    for name in ["both", "file"] {
        assert!(tree(name).join("target/debug/deps/object").exists());
    }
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
