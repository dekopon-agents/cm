use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

/// The clone of a launch whose claim no event has closed. The card, the launch and the claim
/// share `name`.
pub(super) fn open_claim(rig: &Rig, service: &mut Api, lane: &str, name: &str) -> PathBuf {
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

/// An [`open_claim`] that then reported, as each card that finishes does.
fn claim_clone(rig: &Rig, service: &mut Api, lane: &str, name: &str) -> PathBuf {
    let tree = open_claim(rig, service, lane, name);
    service
        .events
        .push(json!({"seq": service.events.len() + 1, "at": rig.now,
        "actor": "worker", "verb": "submit", "event": {"verb": "submit", "card": name,
        "generation": 1, "revision": {"kind": "commit", "commit": service.base}, "adopts": []}}));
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
            "target/merge-checks/doc",
            "target/merge-checks/debug",
            "target/merge-checks/base/target/custom",
            "target/checkout/release",
            "target/wasm32-unknown-unknown/release",
            "examples/providers/one/target/release",
            "examples/providers/one/target/copy/target/debug",
            "examples/providers/one/target/custom/release",
        ];
        let kept = [
            "source",
            "untracked",
            "target/tests.log",
            "target/optimized/Cargo.toml",
            "target/optimized/.git/config",
            "target/merge-checks/tests.log",
            "target/merge-checks/base/Cargo.toml",
            "target/merge-checks/base/uncommitted.rs",
            "target/merge-checks/base/.git/config",
            "target/checkout/Cargo.toml",
            "target/checkout/doc/guide.md",
            "target/unpacked/.fingerprint/keep",
            "target/unpacked/copy/.git",
            "target/optimized/target/doc/.git/config",
            "target/optimized/target/doc/static.files/keep",
            "examples/providers/one/target/doc/.git/config",
            "examples/providers/one/target/doc/static.files/keep",
            "examples/providers/one/target/custom/.git/config",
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
                if build.ends_with("doc") {
                    create(&folder.join("static.files"));
                } else {
                    create(&folder.join(".fingerprint"));
                }
                fs::write(folder.join("output"), "build").unwrap();
            }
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
            for path in builds {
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
    create(&ship.join("static.files"));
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

#[test]
fn source_in_place_of_a_build_is_kept() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let work = rig.path("work");
    let mut heads = Vec::new();
    let tree = claim_clone(&rig, &mut service, "build", "done");
    for path in ["target/doc", "target/custom"] {
        let checkout = tree.join(path);
        create(checkout.parent().unwrap());
        sh(&work, &["clone", "-q", ".", checkout.to_str().unwrap()]);
        fs::write(checkout.join("only-here"), "committed").unwrap();
        sh(&checkout, &["config", "user.email", "t@example.invalid"]);
        sh(&checkout, &["config", "user.name", "t"]);
        sh(&checkout, &["add", "only-here"]);
        sh(&checkout, &["commit", "-q", "-m", "local"]);
        let head = sh(&checkout, &["rev-parse", "HEAD"]);
        fs::write(checkout.join("only-here"), "uncommitted").unwrap();
        create(&checkout.join("release/.fingerprint"));
        create(&checkout.join("static.files"));
        heads.push((checkout, head));
    }
    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    for (checkout, head) in &heads {
        assert_eq!(&sh(checkout, &["rev-parse", "HEAD"]), head, "{stderr}");
        let edit = fs::read_to_string(checkout.join("only-here")).unwrap();
        assert_eq!(edit, "uncommitted");
        assert!(!checkout.join("release").exists(), "{stderr}");
    }
    pass(&rig, &api, 2);
    assert_eq!(requests(&api, "/cards/done").len(), 1);
}

#[test]
fn a_clean_clone_is_not_walked_again_until_the_loop_restarts() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let release = claim_clone(&rig, &mut service, "build", "done").join("target/release");
    let api = serve(service);
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    create(&release.join(".fingerprint"));
    calls(&api, "/health", 4);
    runner.stop();
    assert!(release.exists());
    assert!(requests(&api, "/cards/done").is_empty());

    let runner = rig.run(&api, "60");
    calls(&api, "/cards/done", 1);
    runner.stop();
    assert!(!release.exists());
}

/// A root target, a provider's, and one in a source copy inside a target.
const TARGETS: [&str; 3] = [
    "target",
    "examples/providers/one/target",
    "target/merge-checks/base/target",
];

/// A finished card's clone, with a manifest beside each of `TARGETS`.
fn finished(rig: &Rig, service: &mut Api) -> PathBuf {
    let tree = rig.path("trees/build/done");
    create(tree.parent().unwrap());
    fs::rename(rig.path("work"), &tree).unwrap();
    claim_clone(rig, service, "build", "done");
    fs::write(tree.join(".gitignore"), "target/\n").unwrap();
    for target in TARGETS {
        let package = tree.join(target).parent().unwrap().to_owned();
        create(&package);
        fs::write(package.join("Cargo.toml"), "").unwrap();
    }
    tree
}

#[test]
fn a_checkout_buried_in_a_build_keeps_the_build() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let source = rig.path("source");
    sh(
        &rig.path("work"),
        &["clone", "-q", ".", source.to_str().unwrap()],
    );
    let tree = finished(&rig, &mut service);
    let mut checkouts = Vec::new();
    let mut worktrees = Vec::new();
    let mut linked = Vec::new();
    for target in TARGETS {
        let target = tree.join(target);
        for folder in ["doc", "debug", "wasm32-unknown-unknown/doc"] {
            create(&target.join(folder).join("static.files"));
        }
        for profile in ["debug", "release", "wasm32-unknown-unknown/debug"] {
            create(&target.join(profile).join(".fingerprint"));
        }
        for path in [
            "doc/merge-checks/base",
            "debug/one/two/three/four",
            "wasm32-unknown-unknown/doc/merge-checks/base",
        ] {
            let checkout = target.join(path);
            create(checkout.parent().unwrap());
            sh(&source, &["clone", "-q", ".", checkout.to_str().unwrap()]);
            sh(&checkout, &["config", "user.email", "t@example.invalid"]);
            sh(&checkout, &["config", "user.name", "t"]);
            sh(
                &checkout,
                &["commit", "-q", "--allow-empty", "-m", "only here"],
            );
            let head = sh(&checkout, &["rev-parse", "HEAD"]);
            checkouts.push((checkout, head));
        }
        // A linked worktree has a .git file instead of a folder.
        let worktree = target.join("wasm32-unknown-unknown/debug/merge-checks/base");
        create(&worktree);
        fs::write(worktree.join(".git"), "gitdir: elsewhere").unwrap();
        worktrees.push(worktree);
        // A checkout behind a link is not in the build, and stays either way.
        create(&target.join("release/deps"));
        symlink(&source, target.join("release/deps/link")).unwrap();
        linked.push(target.join("release"));
    }
    let api = serve(service);
    // Two passes of one loop: what is kept is neither walked nor asked about again.
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 3);
    let stderr = text(&runner.stop()).1;
    let lost = checkouts.iter().map(|(checkout, _)| checkout);
    let lost = lost.chain(&worktrees).filter(|c| !c.join(".git").exists());
    let lost: Vec<_> = lost.collect();
    assert!(lost.is_empty(), "{lost:#?} {stderr}");
    for (checkout, head) in &checkouts {
        assert_eq!(&sh(checkout, &["rev-parse", "HEAD"]), head, "{stderr}");
    }
    for build in &linked {
        assert!(!build.exists(), "{}: {stderr}", build.display());
    }
    assert!(source.join(".git").is_dir());
    assert_eq!(requests(&api, "/cards/done").len(), 1);
}

#[test]
fn a_buried_checkout_is_found_however_the_disk_spells_git() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let source = rig.path("source");
    sh(
        &rig.path("work"),
        &["clone", "-q", ".", source.to_str().unwrap()],
    );
    let head = sh(&source, &["rev-parse", "HEAD"]);
    let tree = finished(&rig, &mut service);
    let mut checkouts = Vec::new();
    for target in TARGETS {
        let build = tree.join(target).join("debug");
        create(&build.join(".fingerprint"));
        let checkout = build.join("merge-checks/base");
        create(checkout.parent().unwrap());
        sh(&source, &["clone", "-q", ".", checkout.to_str().unwrap()]);
        fs::rename(checkout.join(".git"), checkout.join(".GiT")).unwrap();
        if !checkout.join(".git").exists() {
            // This disk minds case, so Git sees no checkout here either.
            return;
        }
        checkouts.push(checkout);
    }
    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    let lost: Vec<_> = checkouts.iter().filter(|c| !c.exists()).collect();
    assert!(lost.is_empty(), "{lost:#?} {stderr}");
    for checkout in &checkouts {
        assert_eq!(sh(checkout, &["rev-parse", "HEAD"]), head, "{stderr}");
    }
}

#[test]
fn a_build_that_cannot_be_read_through_is_kept() {
    for target in TARGETS {
        let rig = Rig::new();
        let mut service = rig.basic(vec![]);
        let tree = finished(&rig, &mut service);
        let build = tree.join(target).join("debug");
        let sealed = build.join("one/two/sealed");
        create(&build.join(".fingerprint"));
        create(&sealed.join("base/.git"));
        for n in 0..20 {
            fs::write(build.join(format!("output-{n}")), "build").unwrap();
        }
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o000)).unwrap();
        let api = serve(service);
        let stderr = pass(&rig, &api, 1);
        fs::set_permissions(&sealed, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(stderr.contains("cannot clear builds"), "{stderr}");
        assert!(sealed.join("base/.git").is_dir());
        assert!(build.join(".fingerprint").is_dir());
        for n in 0..20 {
            assert!(build.join(format!("output-{n}")).exists(), "{target}");
        }
    }
}

#[test]
fn cargo_builds_are_cleared_in_debug_and_release() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "done");
    create(&tree.join("src"));
    fs::write(
        tree.join("Cargo.toml"),
        "[package]\nname = \"tiny\"\nedition = \"2024\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(tree.join("src/lib.rs"), "").unwrap();
    let target = tree.join("target");
    for (profile, folder) in [("dev", "debug"), ("release", "release")] {
        let out = Command::new(env!("CARGO"))
            .args(["build", "--offline", "--profile", profile, "--target-dir"])
            .arg(&target)
            .current_dir(&tree)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert!(target.join(folder).join("libtiny.rlib").is_file());
    }
    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    for folder in ["debug", "release"] {
        assert!(!target.join(folder).exists(), "{folder}: {stderr}");
    }
}

#[test]
fn profiles_with_per_unit_fingerprints_are_cleared() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let target = claim_clone(&rig, &mut service, "build", "done").join("target");
    let profiles = ["debug", "release", "wasm32-unknown-unknown/debug"];
    for profile in profiles {
        let build = target.join(profile);
        create(&build.join("build/tiny/0123456789abcdef/fingerprint"));
        fs::write(build.join(".cargo-lock"), "").unwrap();
    }
    let live = claim_clone(&rig, &mut service, "build", "submitted").join("target/debug");
    create(&live);
    fs::write(live.join(".cargo-lock"), "").unwrap();

    let kept = [
        "unmarked/notes",
        "directory/.cargo-lock/notes",
        "linked/notes",
        "doc/.cargo-lock",
        "doc/guide.md",
        "source/.cargo-lock",
        "source/Cargo.toml",
        "checkout/.cargo-lock",
        "checkout/one/two/three/.git",
    ];
    for path in kept {
        let file = target.join(path);
        create(file.parent().unwrap());
        fs::write(file, "keep").unwrap();
    }
    symlink(live.join(".cargo-lock"), target.join("linked/.cargo-lock")).unwrap();

    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    for profile in profiles {
        assert!(!target.join(profile).exists(), "{profile}: {stderr}");
    }
    for path in kept {
        assert_eq!(fs::read_to_string(target.join(path)).unwrap(), "keep");
    }
    assert!(live.join(".cargo-lock").is_file());
    assert!(target.join("linked/.cargo-lock").is_symlink());
}

#[test]
fn only_docs_that_rustdoc_made_are_removed() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let tree = finished(&rig, &mut service);
    let package = rig.path("package");
    create(&package.join("src"));
    fs::write(
        package.join("Cargo.toml"),
        "[package]\nname = \"documented\"\nedition = \"2024\"\n[workspace]\n",
    )
    .unwrap();
    fs::write(package.join("src/lib.rs"), "//! Documented.\n").unwrap();
    let mut made = Vec::new();
    let mut written = Vec::new();
    for target in TARGETS {
        let target = tree.join(target);
        // The toolchain in use says what a real doc folder holds.
        let out = std::process::Command::new(env!("CARGO"))
            .args(["doc", "--offline", "--target-dir"])
            .arg(&target)
            .current_dir(&package)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert!(target.join("doc/documented/index.html").is_file());
        made.extend([target.join("doc"), target.join("debug")]);

        let cross = target.join("wasm32-unknown-unknown");
        create(&cross.join("debug/.fingerprint"));
        made.push(cross.join("debug"));
        written.push(cross.join("doc/guide.md"));
    }
    // The same layouts again, in a clone where the plain doc is handwritten.
    let other = claim_clone(&rig, &mut service, "build", "judged");
    sh(&other, &["init", "-q"]);
    fs::write(other.join(".gitignore"), "target/\n").unwrap();
    for target in TARGETS {
        let target = other.join(target);
        create(&target.join("debug/.fingerprint"));
        fs::write(target.parent().unwrap().join("Cargo.toml"), "").unwrap();
        made.push(target.join("debug"));
        written.push(target.join("doc/guide.md"));
    }
    for guide in &written {
        create(guide.parent().unwrap());
        fs::write(guide, "keep").unwrap();
    }
    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    for build in &made {
        assert!(!build.exists(), "{}: {stderr}", build.display());
    }
    let lost: Vec<_> = written.iter().filter(|guide| !guide.exists()).collect();
    assert!(lost.is_empty(), "{lost:#?} {stderr}");
}

#[test]
fn a_fingerprint_is_no_proof_that_rustdoc_made_a_doc_folder() {
    let rig = Rig::new();
    let mut service = rig.basic(vec![]);
    let tree = finished(&rig, &mut service);
    let mut made = Vec::new();
    let mut written = Vec::new();
    for target in TARGETS {
        let target = tree.join(target);
        for parent in [target.clone(), target.join("wasm32-unknown-unknown")] {
            create(&parent.join("debug/.fingerprint"));
            made.push(parent.join("debug"));
            create(&parent.join("doc/.fingerprint"));
            fs::write(parent.join("doc/guide.md"), "keep").unwrap();
            written.push(parent.join("doc/guide.md"));
        }
    }
    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    for build in &made {
        assert!(!build.exists(), "{}: {stderr}", build.display());
    }
    let lost: Vec<_> = written.iter().filter(|guide| !guide.exists()).collect();
    assert!(lost.is_empty(), "{lost:#?} {stderr}");
}
