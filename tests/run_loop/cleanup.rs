use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

pub(super) fn scene() -> Rig {
    let rig = Rig::new();
    commit(
        &rig.path("work"),
        &[(".gitignore", "target/\ncache/\n*.json\n*.md\n.cm/\n")],
        "Ignore scratch",
    );
    rig
}

pub(super) fn clone_at(rig: &Rig, tree: &Path) {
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

/// The clone of a launch whose claim no event has closed. The card, the launch and the claim
/// share `name`.
pub(super) fn open_claim(rig: &Rig, service: &mut Api, lane: &str, name: &str) -> PathBuf {
    let tree = rig.path(&format!("trees.noindex/{lane}/{name}"));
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

/// An [`open_claim`] that then reported, as each card that finishes does.
pub(super) fn claim_clone(rig: &Rig, service: &mut Api, lane: &str, name: &str) -> PathBuf {
    let tree = open_claim(rig, service, lane, name);
    service
        .events
        .push(json!({"seq": service.events.len() + 1, "at": rig.now,
        "actor": "worker", "verb": "submit", "event": {"verb": "submit", "card": name,
        "generation": 1, "revision": {"kind": "commit", "commit": service.base}, "adopts": []}}));
    tree
}

pub(super) fn serve(service: Api) -> StandIn {
    serve_with(service, |_| None)
}

fn serve_with(
    service: Api,
    answer: impl Fn(&Request) -> Option<(u16, String)> + Send + 'static,
) -> StandIn {
    let saw_later = Cell::new(false);
    StandIn::start(move |req, _| {
        if let Some(reply) = answer(req) {
            return reply;
        }
        if let Some(name) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
            // The adjudicator session finishes on its second pass with an unlocked log.
            let state = if name == "later" && !saw_later.replace(true) {
                "submitted"
            } else {
                name
            };
            return card_reply(name, state);
        }
        if req.path.ends_with("/claims") {
            let mut claim = claimed(req, &service.base);
            claim["generation"] = json!(2);
            return (200, claim.to_string());
        }
        service.answer(req)
    })
}

fn card_reply(name: &str, state: &str) -> (u16, String) {
    let mut view = expired_view(&json!(name), 1);
    view["line"]["card"] = json!(name);
    view["line"]["lane"] = json!("build");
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
    if state == "restored" {
        view["lineage"] = json!("other");
    }
    (200, view.to_string())
}

// The shared pass lock now covers both the pass and any unfinished sweep.
pub(super) fn swept(rig: &Rig) {
    wait_for_lock(rig, "passes.lock");
}

pub(super) fn wait_for_lock(rig: &Rig, name: &str) {
    let lock = fs::File::open(rig.path("state/cm/demo").join(name)).unwrap();
    until(|| match lock.try_lock() {
        Ok(()) => Some(()),
        Err(fs::TryLockError::WouldBlock) => None,
        Err(fs::TryLockError::Error(error)) => panic!("{error}"),
    });
}

pub(super) fn pass(rig: &Rig, api: &StandIn, n: usize) -> String {
    let runner = rig.run(api, "60");
    calls(api, "/health", n);
    swept(rig);
    text(&runner.stop()).1
}

#[test]
fn exit_clears_ignored_files_before_retry_and_preserves_the_source() {
    let rig = scene();
    let mut service = rig.basic(vec![lane("build", &["submitted"], 1, 0)]);
    let tree = open_claim(&rig, &mut service, "build", "submitted");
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
    // The retry starts before the pass clears the source.
    calls(&api, "/health", 1);
    swept(&rig);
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
    let retry = rig.path("trees.noindex/build").join(launch);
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
    let tree = |name: &str| rig.path("trees.noindex/build").join(name);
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
    // Git cannot read the first, and cannot remove a file from the second.
    let uncleared = [("broken", "rev-parse"), ("stuck", "clean")];
    let names = uncleared.map(|(name, _)| name);
    for name in gone.into_iter().chain(kept).chain(names) {
        claim_clone(&rig, &mut service, "build", name);
    }
    fs::remove_file(tree("broken/.git/HEAD")).unwrap();
    let mode = |mode| {
        fs::set_permissions(tree("stuck/cache"), fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(0o555);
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
    let terminal = rig.path("home/terminal");
    let later = tree("later/.git");
    let (read, terminal_read) = mpsc::channel();
    let api = serve_with(service, move |req| {
        req.path.ends_with("/cards/later").then(|| {
            if terminal.is_file() {
                read.send(later.is_dir()).unwrap();
                card_reply("later", "forced")
            } else {
                card_reply("later", "submitted")
            }
        })
    });
    let first = api.hold(1, |req| req.path.ends_with("/cards/later"));
    let runner = rig.run(&api, "1");
    calls(&api, "/cards/later", 1);
    assert!(!tree("later/cache").exists());
    first.send(()).unwrap();
    swept(&rig);
    assert!(tree("later/.git").is_dir());

    fs::write(rig.path("home/terminal"), "").unwrap();
    assert!(
        terminal_read.recv_timeout(WAIT).unwrap(),
        "checkout removed before the terminal read"
    );
    calls(&api, "/cards/unreadable", 2);
    until(|| {
        gone.iter()
            .all(|name| !tree(name).join(".git").exists())
            .then_some(())
    });
    swept(&rig);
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
    let keeping = |stderr: &str, name: &str| -> Vec<String> {
        let start = format!("keeping trees.noindex/build/{name}:");
        let lines = stderr.lines().filter(|l| l.contains(&start));
        lines.map(str::to_owned).collect()
    };
    let reported = [
        ("edit", "uncommitted"),
        ("untracked", "untracked files"),
        ("commit", "not on origin"),
        ("offline", "ls-remote"),
    ];
    for (name, reason) in reported.into_iter().chain(uncleared) {
        let lines = keeping(&stderr, name);
        assert_eq!(lines.len(), 1, "{name}: {stderr}");
        assert!(lines[0].contains(reason), "{stderr}");
    }
    // A card that could not be read is asked for again.
    assert!(keeping(&stderr, "unreadable").len() > 1, "{stderr}");
    let restarted = pass(&rig, &api, requests(&api, "/health").len() + 1);
    mode(0o755);
    for (name, reason) in uncleared {
        let lines = keeping(&restarted, name);
        assert_eq!(lines.len(), 1, "{name}: {restarted}");
        assert!(lines[0].contains(reason), "{restarted}");
        assert!(tree(name).join("cache/output").is_file(), "{restarted}");
        assert!(tree(name).join("source").is_file(), "{restarted}");
        assert!(tree(name).join(".git").is_dir(), "{restarted}");
    }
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
    fs::remove_file(rig.path("trees.noindex/build/missing/.cm/claim.json")).unwrap();
    fs::remove_file(rig.path("logs/build/no-log.log")).unwrap();
    let linked = rig.path("trees.noindex/build/linked");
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
fn scratch_checkouts_lose_only_their_own_ignored_builds_after_exit() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "submitted");
    let scratch = tree.join(".cm/scratch/demo");
    clone_at(&rig, &scratch);
    fs::write(scratch.join(".gitignore"), "target/\ncache/\n").unwrap();
    sh(&scratch, &["commit", "-qam", "Keep notes"]);
    fs::write(scratch.join("source"), "edited").unwrap();
    fs::write(scratch.join("draft.md"), "untracked").unwrap();
    create(&scratch.join("target"));
    fs::write(scratch.join("target/build"), "ignored").unwrap();
    let lock = fs::File::open(rig.path("logs/build/submitted.log")).unwrap();
    lock.try_lock().unwrap();
    let api = serve(service);
    pass(&rig, &api, 1);
    assert!(scratch.join("target/build").exists());
    drop(lock);
    let stderr = pass(&rig, &api, 2);
    assert!(!scratch.join("target").exists(), "{stderr}");
    assert_eq!(
        fs::read_to_string(scratch.join("source")).unwrap(),
        "edited"
    );
    assert_eq!(
        fs::read_to_string(scratch.join("draft.md")).unwrap(),
        "untracked"
    );
    assert_eq!(sh(&scratch, &["log", "-1", "--format=%s"]), "Keep notes");
}

#[test]
fn only_published_clean_second_checkouts_go_with_the_clone() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let names = [
        "done", "edit", "extra", "local", "offline", "during", "late",
    ];
    for name in names {
        let tree = claim_clone(&rig, &mut service, "build", name);
        let second = tree.join(".cm/second");
        clone_at(&rig, &second);
        match name {
            "edit" => fs::write(second.join("source"), "edit").unwrap(),
            "extra" => fs::write(second.join("draft"), "new").unwrap(),
            "local" => drop(sh(&second, &["commit", "-qm", "mine", "--allow-empty"])),
            "offline" => drop(sh(&second, &["remote", "set-url", "origin", "../missing"])),
            _ => {}
        }
    }
    let api = serve(service);
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *"during/.cm/second "*" ls-remote "*) echo late > "$2/../../source" ;;
    *"late/.cm/second "*" ls-remote "*) "$CM_TEST_REAL_GIT" -C "$2/../.." commit --allow-empty -qm late ;;
esac
"#,
    );
    let runner = rig.run_with(command, "1");
    calls(&api, "/health", 2);
    until(|| (!rig.path("trees.noindex/build/done/.git").exists()).then_some(()));
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    for name in names {
        let tree = rig.path("trees.noindex/build").join(name);
        let second = tree.join(".cm/second");
        assert!(tree.join(".cm/packet.md").exists());
        assert!(!second.join("cache").exists(), "{name}: {stderr}");
        if name == "done" {
            assert!(!tree.join(".git").exists(), "{stderr}");
            assert!(!second.exists());
        } else {
            assert!(tree.join(".git").is_dir(), "{name}: {stderr}");
            assert!(second.join(".git").is_dir());
            assert!(second.join("source").is_file());
            if name == "during" {
                assert_eq!(fs::read_to_string(tree.join("source")).unwrap(), "late\n");
            }
            if name == "late" {
                assert_eq!(sh(&tree, &["log", "-1", "--format=%s"]), "late");
            }
            let keeping = format!("keeping trees.noindex/build/{name}:");
            assert_eq!(stderr.matches(&keeping).count(), 1, "{stderr}");
        }
    }
}

#[test]
fn only_the_direct_rebases_published_on_main_are_disposable() {
    for extra in [false, true] {
        let rig = scene();
        let work = rig.path("work");
        commit(&work, &[DIRECT_GRANT], "Allow direct work");
        let mut service = rig.basic(vec![]);
        let tree = claim_clone(&rig, &mut service, "build", "done");
        let claim = tree.join(".cm/claim.json");
        let mut file: Value = serde_json::from_slice(&fs::read(&claim).unwrap()).unwrap();
        file["direct"] = json!(true);
        fs::write(claim, file.to_string()).unwrap();
        sh(&tree, &["checkout", "-q", "--detach"]);
        fs::write(tree.join("source"), "direct").unwrap();
        if extra {
            // An unrelated reflog entry with the very same patch.
            sh(&tree, &["commit", "-qam", "private"]);
            sh(&tree, &["reset", "--soft", "HEAD^"]);
        }
        commit(&work, &[("other", "first")], "Move main");
        sh(
            &work,
            &["commit", "--allow-empty", "-qm", "Move main again"],
        );
        tool(
            &tree.join(".git/hooks"),
            "pre-rebase",
            r#"git -C "$HOME/../work" push -q origin HEAD:main"#,
        );
        let api = serve(service);
        let out = rig
            .cmd(&api)
            .args(["submit", "--worktree"])
            .arg(&tree)
            .args(["--launch", "done", "--summary", "Direct edit"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            sh(&rig.path("origin.git"), &["show", "main:source"]),
            "direct"
        );
        assert_eq!(
            sh(&tree, &["rev-parse", "HEAD^"]),
            sh(&work, &["rev-parse", "HEAD"])
        );
        let stderr = pass(&rig, &api, 1);
        assert_eq!(tree.join(".git").exists(), extra, "{stderr}");
        if extra {
            assert!(stderr.contains("not on origin"), "{stderr}");
        }
    }
}

#[test]
fn a_linked_rebase_record_cannot_excuse_a_private_commit() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "done");
    let claim = tree.join(".cm/claim.json");
    let mut file: Value = serde_json::from_slice(&fs::read(&claim).unwrap()).unwrap();
    file["direct"] = json!(true);
    fs::write(claim, file.to_string()).unwrap();
    let onto = sh(&tree, &["rev-parse", "HEAD"]);
    fs::write(tree.join("source"), "same change").unwrap();
    sh(&tree, &["commit", "-qam", "private"]);
    let private = sh(&tree, &["rev-parse", "HEAD"]);
    let pushed = commit(&rig.path("work"), &[("source", "same change")], "public");
    let record = json!({"before": [private], "onto": onto, "pushed": pushed});
    fs::write(rig.path("elsewhere"), record.to_string()).unwrap();
    symlink(rig.path("elsewhere"), tree.join(".cm/rebased.json")).unwrap();
    let stderr = pass(&rig, &serve(service), 1);
    assert!(tree.join(".git").is_dir(), "{stderr}");
    assert!(stderr.contains("not on origin"), "{stderr}");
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
    fs::write(broken.join("other.md"), "scratch").unwrap();
    let api = serve(service);
    let stderr = pass(&rig, &api, 1);
    assert!(nested.join("cache/output").is_file(), "{stderr}");
    assert_eq!(fs::read_to_string(linked.join("draft")).unwrap(), "edit");
    assert!(!tree.join("cache").exists());
    assert!(broken.join("cache/output").is_file());
    assert!(!broken.join("other.md").exists());
    assert!(
        stderr.contains("keeping trees.noindex/build/broken:"),
        "{stderr}"
    );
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
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    assert!(matches!(locked, Err(fs::TryLockError::WouldBlock)));
    assert!(tree.join("cache/output").is_file(), "{stderr}");
    assert!(stderr.contains("was replaced"), "{stderr}");
}

#[test]
fn adjudicator_clones_wait_for_the_log_then_the_card() {
    let rig = scene();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!("{settings}\n[adjudicate]\n"));
    let logs = rig.path("adjudicate/logs");
    create(&logs);
    for name in ["later", "no-log", "no-record", "other", "root"] {
        let session = rig.path("adjudicate/sessions").join(name);
        if name == "root" {
            clone_at(&rig, &session);
        }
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
    let session = rig.path("adjudicate/sessions/later");
    create(&session.join(".cm"));
    fs::write(session.join(".cm/packet.md"), "packet").unwrap();
    fs::write(session.join("notes.md"), "notes").unwrap();
    create(&session.join("build"));
    fs::write(session.join("build/CACHEDIR.TAG"), "cache").unwrap();
    create(&session.join("notes"));
    fs::write(session.join("notes/draft"), "notes").unwrap();
    clone_at(&rig, &session.join("group/two"));
    fs::write(session.join("group/CACHEDIR.TAG"), "cache").unwrap();
    clone_at(&rig, &session.join("dirty"));
    fs::write(session.join("dirty/source"), "edit").unwrap();
    clone_at(&rig, &session.join("outer"));
    clone_at(&rig, &session.join("outer/cache/deep/inner"));
    symlink(
        rig.path("adjudicate/sessions/no-record"),
        session.join("link"),
    )
    .unwrap();
    let lock = fs::File::open(logs.join("later.log")).unwrap();
    lock.try_lock().unwrap();
    let api = serve(rig.basic(vec![]));
    pass(&rig, &api, 1);
    assert!(session.join("one/cache/output").is_file());
    assert!(session.join("build/CACHEDIR.TAG").is_file());
    drop(lock);
    pass(&rig, &api, 2);
    assert!(!session.join("build").exists());
    assert!(session.join("notes/draft").is_file());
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
    assert!(rig.path("adjudicate/sessions/root/cache/output").is_file());
    for name in ["no-log", "no-record", "other", "root"] {
        assert!(
            rig.path("adjudicate/sessions")
                .join(name)
                .join("one/cache/output")
                .exists()
        );
    }
}

// Run each preservation case against both kinds of clone.
fn finished_pair(rig: &Rig, service: &mut Api) -> [PathBuf; 2] {
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!("{settings}\n[adjudicate]\n"));
    create(&rig.path("adjudicate/logs"));
    fs::write(rig.path("adjudicate/logs/session.log"), "log").unwrap();
    let record = json!({"epoch":"demo", "card":"done", "opened":1, "at":rig.now});
    fs::write(
        rig.path("adjudicate/logs/session.yield.json"),
        record.to_string(),
    )
    .unwrap();
    let session = rig.path("adjudicate/sessions/session/repo");
    clone_at(rig, &session);
    [claim_clone(rig, service, "build", "done"), session]
}

#[cfg(debug_assertions)]
fn short_cleans(rig: &Rig, api: &StandIn, script: &str) -> Command {
    let mut command = rig.git_wrapper(api, script);
    command
        .env("CM_TEST_SHORT_CLEAN", "1")
        .env("CM_TEST_GRACE_MS", "10")
        .env("CM_TEST_EVERY_MS", "200");
    command
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_clean_waits_for_neighbours_and_the_launch_lock() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let [worker, neighbour] = finished_pair(&rig, &mut service);
    let remainder = worker.join("cache/rest");
    fs::write(&remainder, "scratch").unwrap();
    let api = serve(service);
    let mut command = short_cleans(
        &rig,
        &api,
        r#"
case " $* " in
    *" clean -dfqX "*)
        if [ -f "$2/cache/rest" ] && [ -f "$2/cache/output" ]; then
            rm "$2/cache/output" || exit 1
            exec sleep 15
        fi ;;
esac
"#,
    );
    // The timeout takes the first sweep. The second must reach the session first.
    command.env("CM_TEST_SWEEP_SECONDS", "1");
    let resume = api.hold(1, |req| req.path.ends_with("/cards/done"));
    let runner = rig.run_with(command, "1");
    calls(&api, "/cards/done", 1);
    assert!(!worker.join("cache/output").exists());
    assert!(!neighbour.join("cache/output").exists());
    assert!(remainder.is_file());
    let lock = fs::File::open(rig.path("logs/build/done.log")).unwrap();
    lock.try_lock().unwrap();
    resume.send(()).unwrap();
    until(|| (!neighbour.join(".git").exists()).then_some(()));
    drain::more_passes(&api, 1);
    assert!(remainder.is_file());

    // The retry must rediscover both the claim and records made since the timeout.
    let claim = worker.join(".cm/claim.json");
    let saved = worker.join(".cm/saved");
    fs::rename(&claim, &saved).unwrap();
    drop(lock);
    drain::more_passes(&api, 1);
    assert!(remainder.is_file());
    leave_result(&worker.join("cache/nested"));
    fs::write(worker.join("source"), "edit").unwrap();
    fs::rename(saved, claim).unwrap();
    until(|| (!remainder.exists()).then_some(()));
    let stderr = text(&runner.stop()).1;
    assert!(!remainder.exists(), "{stderr}");
    assert_eq!(fs::read_to_string(worker.join("source")).unwrap(), "edit");
    assert_eq!(
        fs::read_to_string(worker.join("cache/nested/.cm/result.json")).unwrap(),
        "unsent"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("trees.noindex/build/done") && line.contains("timed out")),
        "{stderr}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn interrupted_clean_retries_once_per_outer_checkout() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let [worker, session] = finished_pair(&rig, &mut service);
    let stuck = claim_clone(&rig, &mut service, "build", "stuck");
    let failed = claim_clone(&rig, &mut service, "build", "failed");
    for child in ["one", "two"] {
        clone_at(&rig, &worker.join(".cm").join(child));
    }
    clone_at(&rig, &session.join(".cm/inner"));
    let api = serve(service);
    let command = short_cleans(
        &rig,
        &api,
        r#"
case " $* " in
    *" clean -dfqX "*)
        echo "${2##*/}" >> "$HOME/cleans"
        case "$2" in
            */failed) echo 'timed out after 1s (Local)' >&2; exit 1 ;;
            */stuck) exec sleep 15 ;;
            */one|*/two|*/inner)
                # Each child times out on its first clean, in either traversal order.
                if [ -f "$2/cache/output" ]; then
                    rm "$2/cache/output" || exit 1
                    exec sleep 15
                fi ;;
        esac ;;
esac
"#,
    );
    let runner = rig.run_with(command, "1");
    until(|| (!session.join(".git").exists()).then_some(()));
    let stderr = text(&runner.stop()).1;
    let cleans = fs::read_to_string(rig.path("home/cleans")).unwrap();
    let attempts = |name| cleans.lines().filter(|line| *line == name).count();
    assert_eq!(attempts("failed"), 1, "{cleans}: {stderr}");
    assert_eq!(attempts("stuck"), 2, "{cleans}: {stderr}");
    assert_eq!(attempts("done"), 2, "{cleans}: {stderr}");
    for name in ["failed", "stuck", "done"] {
        let kept = format!("keeping trees.noindex/build/{name}:");
        let mut reports = stderr.lines().filter(|line| line.contains(&kept));
        assert!(reports.next().unwrap().contains("timed out"), "{stderr}");
        assert!(reports.next().is_none(), "{stderr}");
    }
    for child in ["one", "two"] {
        assert!(!worker.join(".cm").join(child).join("cache/output").exists());
    }
    for tree in [failed, stuck, worker] {
        assert!(tree.join(".git").is_dir(), "{stderr}");
    }
    assert_eq!(attempts("inner"), 2, "{cleans}: {stderr}");
    assert!(!session.join(".git").exists(), "{stderr}");
}

#[test]
fn nested_run_records_survive_cleanup_of_an_ignored_parent() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    for tree in &trees {
        let demo = tree.join(".cm/scratch/demo");
        clone_at(&rig, &demo);
        let inner = demo.join("target/inner");
        clone_at(&rig, &inner);
        create(&inner.join(".cm"));
        fs::write(inner.join(".cm/result.json"), "unsent").unwrap();
    }
    let api = serve(service);
    for n in 1..=2 {
        let stderr = pass(&rig, &api, n);
        for tree in &trees {
            let demo = tree.join(".cm/scratch/demo");
            let inner = demo.join("target/inner");
            assert!(!demo.join("cache").exists(), "{stderr}");
            assert!(!inner.join("cache").exists(), "{stderr}");
            assert_eq!(
                fs::read_to_string(inner.join(".cm/result.json")).unwrap(),
                "unsent"
            );
            for checkout in [tree, &demo, &inner] {
                assert!(checkout.join(".git").is_dir(), "{stderr}");
            }
        }
    }
}

// A previous cleanup removed the checkout, leaving only cm's ignored records.
fn leave_result(dir: &Path) {
    let records = dir.join(".cm");
    create(&records);
    fs::write(records.join(".gitignore"), "*\n").unwrap();
    fs::write(records.join("result.json"), "unsent").unwrap();
}

#[test]
fn records_without_a_checkout_keep_the_scratch_parent_but_not_its_builds() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    let builds = Path::new("target/trees.noindex/build");
    for tree in &trees {
        let demo = tree.join(".cm/scratch/demo");
        clone_at(&rig, &demo);
        let inner = demo.join(builds).join("inner");
        leave_result(&inner);
        // Opening a deeper folder for its ignore file must still spare its records.
        let reports = inner.join(".cm/reports");
        create(&reports);
        fs::write(reports.join(".gitignore"), "*\n").unwrap();
        fs::write(reports.join("pending.json"), "pending").unwrap();
        fs::write(demo.join(builds).join("output"), "scratch").unwrap();
    }
    let api = serve(service);
    for n in 1..=2 {
        let stderr = pass(&rig, &api, n);
        for tree in &trees {
            let demo = tree.join(".cm/scratch/demo");
            let records = demo.join(builds).join("inner/.cm");
            assert_eq!(fs::read(records.join("result.json")).unwrap(), b"unsent");
            assert_eq!(
                fs::read(records.join("reports/pending.json")).unwrap(),
                b"pending"
            );
            assert!(!demo.join(builds).join("output").exists(), "{stderr}");
            assert!(!demo.join("cache").exists(), "{stderr}");
            assert!(demo.join(".git").is_dir(), "{stderr}");
            assert!(tree.join(".git").is_dir(), "{stderr}");
        }
        assert_eq!(
            stderr.matches("would erase records in").count(),
            trees.len(),
            "{stderr}"
        );
    }
}

#[test]
fn records_without_a_checkout_inside_cm_let_the_parent_go() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    for tree in &trees {
        leave_result(&tree.join(".cm/scratch/removed"));
    }
    let api = serve(service);
    for n in 1..=2 {
        let stderr = pass(&rig, &api, n);
        for tree in &trees {
            let result = tree.join(".cm/scratch/removed/.cm/result.json");
            assert_eq!(fs::read(result).unwrap(), b"unsent", "{stderr}");
            assert!(!tree.join(".git").exists(), "{stderr}");
            assert!(!tree.join("source").exists(), "{stderr}");
        }
    }
}

#[test]
fn records_created_during_origin_checks_keep_the_whole_group() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    for tree in &trees {
        clone_at(&rig, &tree.join(".cm/scratch/demo"));
    }
    let api = serve(service);
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *"/scratch/demo "*" ls-remote "*)
        mkdir -p "$2/target/inner/.cm"
        echo unsent > "$2/target/inner/.cm/result.json" ;;
esac
"#,
    );
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    for tree in trees {
        let demo = tree.join(".cm/scratch/demo");
        let result = demo.join("target/inner/.cm/result.json");
        assert_eq!(fs::read(result).unwrap(), b"unsent\n", "{stderr}");
        assert!(demo.join(".git").is_dir(), "{stderr}");
        assert!(tree.join(".git").is_dir(), "{stderr}");
    }
    assert_eq!(
        stderr.matches("would erase records in").count(),
        2,
        "{stderr}"
    );
}

#[test]
fn inner_ignore_rules_spare_edits_tracked_by_ancestor_checkouts() {
    let rig = scene();
    commit(
        &rig.path("work"),
        &[
            ("examples/sample", "published"),
            ("examples/deep/out[1]/sample", "published"),
        ],
        "Track the fixtures",
    );
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    for tree in &trees {
        let demo = tree.join(".cm/scratch/demo");
        clone_at(&rig, &demo);
        let examples = demo.join("examples");
        for dir in [&examples, &examples.join("deep")] {
            sh(dir, &["init", "-q"]);
            fs::write(dir.join(".git/info/exclude"), "*\n").unwrap();
        }
        for dir in [&examples, &examples.join("deep/out[1]")] {
            fs::write(dir.join("sample"), "edited").unwrap();
            fs::write(dir.join("output"), "build").unwrap();
        }
    }
    let stderr = pass(&rig, &serve(service), 1);
    for tree in trees {
        let examples = tree.join(".cm/scratch/demo/examples");
        for dir in [&examples, &examples.join("deep/out[1]")] {
            assert_eq!(fs::read(dir.join("sample")).unwrap(), b"edited");
            assert!(!dir.join("output").exists(), "{stderr}");
        }
        assert!(tree.join(".git").is_dir(), "{stderr}");
    }
}

fn published_records() -> Rig {
    let rig = scene();
    let work = rig.path("work");
    create(&work.join("store/one/.cm"));
    fs::write(work.join("store/one/.cm/state.txt"), "published").unwrap();
    sh(&work, &["add", "-f", "store/one/.cm/state.txt"]);
    commit(&work, &[], "Publish state");
    rig
}

#[test]
fn published_cm_files_let_clean_checkouts_go() {
    let rig = published_records();
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    for tree in &trees {
        clone_at(&rig, &tree.join(".cm/scratch/demo"));
    }
    let stderr = pass(&rig, &serve(service), 1);
    for tree in trees {
        assert!(!tree.join(".git").exists(), "{stderr}");
        assert!(!tree.join(".cm/scratch/demo").exists(), "{stderr}");
    }
}

#[test]
fn ignored_results_beside_published_cm_files_keep_the_group() {
    let rig = published_records();
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    for tree in &trees {
        let demo = tree.join(".cm/scratch/demo");
        clone_at(&rig, &demo);
        fs::write(demo.join("store/one/.cm/result.json"), "unsent").unwrap();
    }
    let stderr = pass(&rig, &serve(service), 1);
    for tree in trees {
        let demo = tree.join(".cm/scratch/demo");
        assert_eq!(
            fs::read(demo.join("store/one/.cm/result.json")).unwrap(),
            b"unsent"
        );
        assert!(!demo.join("cache").exists(), "{stderr}");
        assert!(demo.join(".git").is_dir(), "{stderr}");
        assert!(tree.join(".git").is_dir(), "{stderr}");
    }
}

#[test]
fn outer_ignore_rules_cannot_clean_inside_a_tracked_nested_checkout() {
    let rig = scene();
    commit(
        &rig.path("work"),
        &[("examples/sample", "outer"), ("demo[1]/sample", "outer")],
        "Track files inside the future checkouts",
    );
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    let names = ["examples", "demo[1]", "target/deep/inner", "samples/inner"];
    for tree in &trees {
        create(&tree.join("target/deep/inner"));
        fs::write(tree.join("target/deep/inner/sample"), "tracked").unwrap();
        sh(tree, &["add", "-f", "target/deep/inner/sample"]);
        fs::write(tree.join("target/deep/log"), "scratch").unwrap();
        create(&tree.join("samples/inner"));
        fs::write(tree.join("samples/draft"), "work").unwrap();
        fs::write(
            tree.join(".git/info/exclude"),
            "samples/*\n!samples/draft\n",
        )
        .unwrap();
        for name in names {
            let nested = tree.join(name);
            sh(&nested, &["init", "-q"]);
            fs::write(nested.join("notes.md"), "original").unwrap();
            sh(&nested, &["add", "-f", "notes.md"]);
            fs::write(nested.join("notes.md"), "local edit").unwrap();
            create(&nested.join("cache"));
            fs::write(nested.join("cache/file"), "local").unwrap();
        }
        create(&tree.join("demo1"));
        fs::write(tree.join("demo1/notes.md"), "scratch").unwrap();
    }
    let stderr = pass(&rig, &serve(service), 1);
    for tree in trees {
        for name in names {
            let nested = tree.join(name);
            assert_eq!(
                fs::read_to_string(nested.join("notes.md")).ok().as_deref(),
                Some("local edit"),
                "{stderr}"
            );
            assert!(nested.join("cache/file").exists());
        }
        assert!(!tree.join("demo1/notes.md").exists());
        assert!(!tree.join("target/deep/log").exists());
        assert!(tree.join("samples/draft").exists());
        assert!(!tree.join("cache").exists());
    }
}

fn with_submodule() -> Rig {
    let rig = scene();
    let work = rig.path("work");
    sh(
        &work,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &rig.path("origin.git").to_string_lossy(),
            "vendor",
        ],
    );
    commit(&work, &[], "Add a submodule");
    rig
}

#[test]
fn files_in_uninitialized_submodules_keep_the_clone() {
    let rig = with_submodule();
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    let empty = claim_clone(&rig, &mut service, "build", "empty");
    for tree in &trees {
        fs::write(tree.join("vendor/draft.rs"), "draft").unwrap();
    }
    let stderr = pass(&rig, &serve(service), 1);
    assert!(!empty.join(".git").exists(), "{stderr}");
    for tree in trees {
        assert!(tree.join("vendor/draft.rs").exists(), "{stderr}");
        assert!(tree.join(".git").exists());
        assert!(!tree.join("cache").exists());
    }
}

#[test]
fn deinitialized_module_repositories_keep_the_clone() {
    let rig = with_submodule();
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    for tree in &trees {
        let update = [
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "update",
            "--init",
        ];
        sh(tree, &update);
        let module = tree.join("vendor");
        sh(&module, &["checkout", "-qb", "saved"]);
        sh(
            &module,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                "unpublished",
                "--allow-empty",
            ],
        );
        sh(tree, &update);
        sh(tree, &["submodule", "deinit", "-q", "vendor"]);
    }
    let stderr = pass(&rig, &serve(service), 1);
    for tree in trees {
        assert!(tree.join(".git/modules/vendor").is_dir(), "{stderr}");
        assert_eq!(
            sh(
                &tree,
                &[
                    "--git-dir=.git/modules/vendor",
                    "log",
                    "-1",
                    "--format=%s",
                    "saved"
                ]
            ),
            "unpublished"
        );
        assert!(!tree.join("cache").exists());
    }
}

#[test]
fn a_pull_request_head_proves_publication_after_squash_and_branch_deletion() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "done");
    sh(&tree, &["checkout", "-qb", "topic"]);
    fs::write(tree.join("source"), "published").unwrap();
    sh(&tree, &["commit", "-qam", "topic"]);
    sh(
        &tree,
        &["push", "-q", "origin", "topic", "HEAD:refs/pull/1/head"],
    );
    let work = rig.path("work");
    sh(&work, &["fetch", "-q", "origin"]);
    sh(&work, &["merge", "--squash", "origin/topic"]);
    commit(&work, &[], "Squash topic");
    sh(&work, &["push", "-q", "origin", "--delete", "topic"]);
    // The advertised pull request already proves publication, even if
    // downloading the newer main would fail.
    let api = serve(service);
    let command = rig.git_wrapper(&api, r#"case " $* " in *" fetch "*) exit 1 ;; esac"#);
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    assert!(!tree.join(".git").exists(), "{stderr}");
    assert!(tree.join(".cm/claim.json").is_file());
}

#[test]
fn a_fetch_to_prove_publication_starts_no_maintenance_in_the_clone() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "done");
    sh(&tree, &["checkout", "-qb", "topic"]);
    sh(&tree, &["commit", "--allow-empty", "-qm", "topic"]);
    let pull = "HEAD:refs/pull/1/head";
    sh(&tree, &["push", "-q", "origin", pull]);
    // Another push moves the pull request on, so its tip has to be fetched.
    let work = rig.path("work");
    sh(&work, &["fetch", "-q", "origin", "refs/pull/1/head"]);
    sh(&work, &["checkout", "-q", "--detach", "FETCH_HEAD"]);
    sh(&work, &["commit", "--allow-empty", "-qm", "more"]);
    sh(&work, &["push", "-q", "origin", pull]);
    // A negative limit makes the task due at every automatic run.
    for (key, value) in [
        ("maintenance.auto", "true"),
        ("maintenance.loose-objects.enabled", "true"),
        ("maintenance.loose-objects.auto", "-1"),
    ] {
        sh(&tree, &["config", key, value]);
    }
    let api = serve(service);
    let trace = rig.path("trace");
    let mut command = rig.cmd(&api);
    command.env("GIT_TRACE", &trace);
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    let trace = fs::read_to_string(trace).unwrap();
    assert!(trace.contains("--no-write-fetch-head"), "no fetch: {trace}");
    assert!(!trace.contains("git maintenance"), "{trace}");
    let left: Vec<_> = fs::read_dir(&tree)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, [".cm"], "{stderr}");
}

#[test]
fn a_branch_tip_settles_a_clone_without_fetching_pull_requests() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "done");
    let work = rig.path("work");
    sh(&work, &["checkout", "-qb", "topic"]);
    sh(&work, &["commit", "--allow-empty", "-qm", "unmerged"]);
    sh(&work, &["push", "-q", "origin", "HEAD:refs/pull/1/head"]);
    sh(&work, &["checkout", "-q", "main"]);
    sh(&work, &["commit", "--allow-empty", "-qm", "main moves on"]);
    sh(&work, &["push", "-q", "origin", "main"]);
    let api = serve(service);
    // Refuse a second fetch: main's new tip, fetched alone, proves the clone's commit.
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" --no-write-fetch-head "*)
        [ "$(cat | tee -a "$HOME/tips" | wc -l)" -eq 1 ] && mkdir "$HOME/fetched" || exit 1
        exec "$CM_TEST_REAL_GIT" "$@" < "$HOME/tips" ;;
esac
"#,
    );
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    assert!(rig.path("home/fetched").is_dir(), "no fetch: {stderr}");
    assert!(!tree.join(".git").exists(), "{stderr}");
}

#[test]
fn a_partial_clone_is_asked_only_for_the_tips_it_has() {
    let rig = scene();
    let origin = rig.path("origin.git");
    sh(&origin, &["config", "uploadpack.allowFilter", "true"]);
    let mut service = rig.basic(vec![]);
    let [full, session] = finished_pair(&rig, &mut service);
    let [published, local] = ["published", "local"].map(|name| {
        let tree = session.with_file_name(name);
        let (from, to) = (origin.to_str().unwrap(), tree.to_str().unwrap());
        let filter = "--filter=blob:none";
        // Git ignores the filter when it copies a local path.
        sh(&origin, &["clone", "-q", "--no-local", filter, from, to]);
        assert_eq!(sh(&tree, &["config", "remote.origin.promisor"]), "true");
        tree
    });
    fs::remove_dir_all(&session).unwrap();
    sh(&local, &["config", "user.email", "t@example.invalid"]);
    sh(&local, &["config", "user.name", "t"]);
    sh(&local, &["commit", "--allow-empty", "-qm", "never pushed"]);
    let unpushed = sh(&local, &["rev-parse", "HEAD"]);
    // A branch stays at the clones' commit, and origin moves on: main's new tip, then two
    // pull requests.
    let work = rig.path("work");
    sh(&work, &["push", "-q", "origin", "HEAD:refs/heads/stays"]);
    let tips = ["main", "refs/pull/1/head", "refs/pull/2/head"].map(|name| {
        sh(&work, &["commit", "--allow-empty", "-qm", name]);
        sh(&work, &["push", "-q", "origin", &format!("HEAD:{name}")]);
        sh(&work, &["rev-parse", "HEAD"])
    });
    let api = serve(service);
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" --batch-check="*) "$CM_TEST_REAL_GIT" "$@" | tee -a "$HOME/probed"; exit ;;
    *" --no-write-fetch-head "*) tee -a "$HOME/asked" | "$CM_TEST_REAL_GIT" "$@"; exit ;;
esac
"#,
    );
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    // A tip Git downloaded to answer would not be missing.
    let probed = fs::read_to_string(rig.path("home/probed")).unwrap();
    for tip in &tips {
        let missing = format!("{tip} missing\n");
        assert_eq!(probed.matches(&missing).count(), 3, "{probed}{stderr}");
    }
    // Only the clone with a commit of its own fetches: branches, then pull requests.
    let asked = fs::read_to_string(rig.path("home/asked")).unwrap();
    assert_eq!(asked.lines().collect::<Vec<_>>(), tips, "{stderr}");
    for tree in [full, published] {
        assert!(!tree.join(".git").exists(), "{stderr}");
    }
    assert!(local.join(".git").is_dir(), "{stderr}");
    let why = format!("commit {unpushed} is not on origin");
    assert!(stderr.contains(&why), "{stderr}");
}

#[test]
fn deleted_unrelated_branches_and_tracking_reflogs_are_not_local_work() {
    let rig = scene();
    let work = rig.path("work");
    sh(&work, &["checkout", "-qb", "other"]);
    sh(&work, &["commit", "--allow-empty", "-qm", "elsewhere"]);
    sh(&work, &["push", "-q", "origin", "other"]);
    let mut service = rig.basic(vec![]);
    let trees = finished_pair(&rig, &mut service);
    sh(&work, &["commit", "--allow-empty", "-qm", "also elsewhere"]);
    sh(&work, &["push", "-q", "origin", "other"]);
    for tree in &trees {
        sh(tree, &["fetch", "-q", "origin"]);
        sh(tree, &["update-ref", "refs/remotes/origin/other", "HEAD"]);
    }
    let stale = claim_clone(&rig, &mut service, "build", "stale-branch");
    sh(&work, &["push", "-q", "origin", "--delete", "other"]);
    let stderr = pass(&rig, &serve(service), 1);
    for tree in trees.into_iter().chain([stale]) {
        assert!(!tree.join(".git").exists(), "{stderr}");
    }
}

#[test]
fn local_reflogs_tags_and_stashes_still_count_as_work() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let mut trees = Vec::new();
    for name in ["head-log", "branch-log", "tag", "stash"] {
        let tree = claim_clone(&rig, &mut service, "build", name);
        match name {
            "stash" => {
                fs::write(tree.join("source"), "pending").unwrap();
                sh(&tree, &["stash", "push", "-q"]);
            }
            "head-log" => {
                sh(&tree, &["checkout", "--detach", "-q"]);
                sh(
                    &tree,
                    &["commit", "--allow-empty", "-qm", "only in HEAD log"],
                );
                sh(&tree, &["checkout", "-q", "main"]);
            }
            _ => {
                let id = sh(&tree, &["commit-tree", "HEAD^{tree}", "-m", "saved"]);
                if name == "tag" {
                    sh(&tree, &["tag", "saved", &id]);
                } else {
                    sh(&tree, &["branch", "side", &id]);
                    sh(&tree, &["branch", "-f", "side", "HEAD"]);
                }
            }
        }
        trees.push(tree);
    }
    let stderr = pass(&rig, &serve(service), 1);
    for tree in trees {
        assert!(tree.join(".git").is_dir(), "{stderr}");
        assert!(!tree.join("cache").exists());
    }
}

#[test]
fn an_ignored_gitignore_keeps_the_untracked_file_it_reveals() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let [worker, session] = finished_pair(&rig, &mut service);
    let unfinished = open_claim(&rig, &mut service, "build", "submitted");
    let released = service.events.len() as u64 + 1;
    service
        .events
        .push(release_event(released, rig.now, "submitted", 1));
    sh(&unfinished, &["checkout", "-qb", "card/demo/submitted"]);
    let trees = [&worker, &session, &unfinished];
    let status = |tree: &Path| sh(tree, &["status", "--porcelain", "--untracked-files=all"]);
    for tree in trees {
        let fixtures = tree.join("fixtures");
        create(&fixtures);
        // The file ignores itself, and alone reveals what *.json hides.
        fs::write(fixtures.join(".gitignore"), "*\n!example.json\n").unwrap();
        fs::write(fixtures.join("example.json"), "work").unwrap();
        fs::write(fixtures.join("other.json"), "scratch").unwrap();
        assert!(status(tree).contains("?? fixtures/example.json"));
    }
    let mut retry = rig.basic(vec![lane("build", &["submitted"], 1, 0)]);
    retry.events.clone_from(&service.events);

    let api = serve(service);
    for n in 1..=2 {
        // A fresh loop has no memory of the last sweep, so it cleans again.
        let stderr = pass(&rig, &api, n);
        for tree in trees {
            assert!(tree.join(".git").is_dir(), "sweep {n}: {stderr}");
            assert!(tree.join("source").is_file());
            assert!(
                status(tree).contains("?? fixtures/example.json"),
                "sweep {n}: {stderr}"
            );
            for scratch in ["cache", "fixtures/other.json"] {
                assert!(!tree.join(scratch).exists(), "sweep {n}: {stderr}");
            }
            fs::write(tree.join("fixtures/other.json"), "scratch").unwrap();
        }
    }

    let api = serve(retry);
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    let launch = requests(&api, "/claims")[0].json()["launch"]
        .as_str()
        .unwrap()
        .to_owned();
    let retry = rig.path("trees.noindex/build").join(launch);
    assert_eq!(
        fs::read_to_string(retry.join("fixtures/example.json"))
            .ok()
            .as_deref(),
        Some("work"),
        "{stderr}"
    );
    assert!(!retry.join("fixtures/other.json").exists());
}

#[test]
fn gitignore_files_inside_ignored_folders_outlive_the_scratch_beside_them() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let [worker, session] = finished_pair(&rig, &mut service);
    let unfinished = claim_clone(&rig, &mut service, "build", "submitted");
    let rules = [
        "cache/.gitignore",
        "cache/deep/er/.gitignore",
        "nested/target/.gitignore",
        "cache/od[d] *?/.gitignore",
    ];
    let scratch = [
        "cache/output",
        "cache/deep/output",
        "cache/deep/er/keep.json",
        "cache/plain/output",
        "nested/target/output",
        "cache/od[d] *?/output",
        "target/output",
    ];
    let trees = [&worker, &session, &unfinished];
    for tree in trees {
        // An edit keeps the finished clones.
        fs::write(tree.join("source"), "edited").unwrap();
        for file in rules.iter().chain(&scratch) {
            create(tree.join(file).parent().unwrap());
            fs::write(tree.join(file), "!keep.json\n").unwrap();
        }
    }
    let clean = claim_clone(&rig, &mut service, "build", "judged");
    fs::write(clean.join("cache/.gitignore"), "*\n").unwrap();
    let api = serve(service);
    for n in 1..=2 {
        let stderr = pass(&rig, &api, n);
        for tree in trees {
            for file in rules {
                assert!(tree.join(file).is_file(), "sweep {n}, {file}: {stderr}");
            }
            for file in scratch {
                assert!(!tree.join(file).exists(), "sweep {n}, {file}: {stderr}");
            }
            assert!(!tree.join("cache/plain").exists(), "{stderr}");
            assert_eq!(fs::read_to_string(tree.join("source")).unwrap(), "edited");
        }
        // The files that stay are still scratch to a finished card's clone.
        assert!(!clean.join(".git").exists(), "{stderr}");
        assert!(!clean.join("cache").exists(), "{stderr}");
    }
}

#[test]
fn a_worker_exit_starts_the_next_card_while_origin_is_still_busy() {
    let rig = scene();
    drain::hold_workers(&rig);
    release::idle_rows(&rig, 1);
    let mut service = rig.basic(vec![lane("build", &["first"], 1, 0)]);
    let done = claim_clone(&rig, &mut service, "build", "done");
    let later = claim_clone(&rig, &mut service, "build", "judged");
    let private = claim_clone(&rig, &mut service, "build", "private");
    sh(&private, &["commit", "--allow-empty", "-qm", "mine"]);
    let ready = rig.path("home/let-worker-finish");
    let next = rig.basic(vec![lane("build", &["next"], 1, 0)]);
    let api = serve_with(service, move |req| {
        if req.path.ends_with("/planned/register") {
            return Some(register::created("planned"));
        }
        (ready.exists() && (req.path == DEMAND || req.path.ends_with("/starts")))
            .then(|| next.answer(req))
    });
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" ls-remote --refs "*)
        echo $$ > "$HOME/checking"
        echo "$2" >> "$HOME/checks"
        i=0
        while [ ! -f "$HOME/continue" ]; do
            [ -d "$HOME" ] && [ "$i" -lt 600 ] || exit 1
            sleep .05
            i=$((i + 1))
        done ;;
esac
"#,
    );
    // Leave room for the ten-second floor and both request waits. The timer starts before demand.
    let every = WAIT * 3;
    let launched = Instant::now();
    let runner = rig.run_with(command, &every.as_secs().to_string());
    calls(&api, DEMAND, 1);
    let first = Instant::now();
    drain::held(&rig, &api);
    let checks = rig.path("home/checks");
    until(|| checks.exists().then_some(()));
    let pid = fs::read_to_string(rig.path("home/checking")).unwrap();
    // Add the card only after the first pass has finished registration.
    calls(&api, LOOP, 1);
    register::push(
        &rig,
        &[(
            "planned",
            &register::card("planned", "o/r", "lane = 'build'"),
        )],
    );
    thread::sleep(Duration::from_secs(10).saturating_sub(first.elapsed()));
    assert_eq!(requests(&api, DEMAND).len(), 1);
    let wake = Instant::now();
    drain::let_go(&rig);
    let claim = calls(&api, "/claims", 2)[1].json();
    let registered = calls(&api, "/planned/register", 1)[0].json();
    let elapsed = wake.elapsed();
    let since_launch = launched.elapsed();
    let counts =
        [DEMAND, UNREGISTERED, "/starts", "/claims", LOOP].map(|path| requests(&api, path).len());
    let releases = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    let during = fs::read_to_string(&checks).unwrap();
    assert!(alive(pid.trim()), "origin check {pid} ended before release");
    fs::write(rig.path("home/continue"), "").unwrap();
    calls(&api, "/asks", 2);
    until(|| (!done.join(".git").exists() && !later.join(".git").exists()).then_some(()));
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    assert!(
        since_launch < every,
        "periodic pass possible after {since_launch:?}: {elapsed:?} {counts:?} {during} {stderr}"
    );
    eprintln!("claim and registration after {elapsed:?}, requests {counts:?}");
    assert!(releases.contains("/git/matching-refs/tags/v"), "{releases}");
    assert_eq!(counts[0], 2);
    assert!(counts[1] >= 1);
    assert_eq!(counts[2..4], [2, 2]);
    assert!(counts[4] >= 1);
    assert_eq!(claim["card"], "next");
    assert_eq!(registered, json!({"lane":"build"}));
    assert_eq!(during, "trees.noindex/build/done\n");
    assert_eq!(fs::read_to_string(checks).unwrap().lines().count(), 3);
    assert_eq!(sh(&private, &["log", "-1", "--format=%s"]), "mine");
    assert!(stderr.contains("not on origin"), "{stderr}");
}

#[test]
fn a_pass_starts_work_before_clearing_and_a_slow_origin_leaves_clones_to_later_passes() {
    let rig = scene();
    let mut service = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
    let [worker, session] = finished_pair(&rig, &mut service);
    let mut trees = vec![worker, session];
    for name in ["judged", "forced", "cancelled"] {
        trees.push(claim_clone(&rig, &mut service, "build", name));
    }
    let api = serve(service);
    drain::hold_workers(&rig);
    // The first clean records which launches have started. Only the first origin check
    // takes a whole sweep, so ignoring the cutoff would clear the other clones too.
    let mut command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" clean -dfqX "*)
        [ -f "$HOME/logs-then" ] || ls "$HOME/../logs/build" > "$HOME/logs-then" ;;
    *" ls-remote --refs "*)
        if [ ! -f "$HOME/checks" ]; then
            sleep "$CM_TEST_SWEEP_SECONDS" || exit 1
        fi
        echo check >> "$HOME/checks" ;;
esac
"#,
    );
    // Release ignores the override, so the fake origin must wait out the default sweep.
    let sweep = Duration::from_secs(if cfg!(debug_assertions) { 4 } else { 30 });
    command.env("CM_TEST_SWEEP_SECONDS", sweep.as_secs().to_string());
    let left = || trees.iter().filter(|t| t.join(".git").exists()).count();
    let every = (sweep.as_secs() + 5).to_string();
    let runner = rig.run_with(command, &every);
    calls(&api, LOOP, 1);
    thread::sleep(sweep);
    swept(&rig);
    let checks = fs::read_to_string(rig.path("home/checks")).unwrap();
    assert_eq!(checks, "check\n", "the pass checked another clone");
    assert!(left() >= trees.len() - 1, "the pass did not stop clearing");
    // Scratch waits for no origin, so the first pass already cleared all of it.
    assert!(trees.iter().all(|t| !t.join("cache/output").exists()));
    let launch = calls(&api, "/claims", 1)[0].json()["launch"].clone();
    let logs = fs::read_to_string(rig.path("home/logs-then")).unwrap();
    let started = format!("{}.log", launch.as_str().unwrap());
    assert!(logs.lines().any(|log| log == started), "{started}: {logs}");
    drain::let_go(&rig);
    until(|| (left() == 0).then_some(()));
    let stderr = text(&runner.stop()).1;
    assert!(!stderr.contains("keeping"), "{stderr}");
}

pub(super) const HOLD_ORIGIN: &str = r#"
case " $* " in
    *" ls-remote --refs "*)
        echo "$2" >> "$HOME/check-paths"
        echo $$ >> "$HOME/checks"
        while [ ! -f "$HOME/continue" ] && [ -d "$HOME" ]; do sleep .05; done ;;
esac
"#;

#[test]
fn scheduled_passes_start_work_and_refresh_the_card_while_origin_is_busy() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let done = claim_clone(&rig, &mut service, "build", "done");
    let offered = rig.basic(vec![lane("build", &["ready"], 1, 0)]);
    let checks = rig.path("home/checks");
    let api = serve_with(service, move |req| {
        (checks.exists() && (req.path == DEMAND || req.path.ends_with("/starts")))
            .then(|| offered.answer(req))
    });
    drain::hold_workers(&rig);
    let runner = rig.run_with(rig.git_wrapper(&api, HOLD_ORIGIN), "1");
    drain::held(&rig, &api);
    drain::more_passes(&api, 2);
    let checks = fs::read_to_string(rig.path("home/checks")).unwrap();
    assert_eq!(checks.lines().count(), 1);
    assert!(alive(checks.trim()));
    assert_eq!(requests(&api, "/cards/done").len(), 1);
    assert!(done.join(".git").exists());
    fs::write(rig.path("home/continue"), "").unwrap();
    calls(&api, "/cards/done", 2);
    until(|| (!done.join(".git").exists()).then_some(()));
    drain::let_go(&rig);
    calls(&api, "/asks", 1);
    runner.stop();
    assert!(done.join(".cm/packet.md").exists());
}

#[test]
fn a_new_pass_during_publication_rechecks_terminal_state_and_lineage() {
    for (name, check, changed) in [
        ("reopened", "ls-remote --refs", "submitted"),
        ("changed-lineage", "ls-remote --refs", "restored"),
        ("reopened", "reflog show", "submitted"),
    ] {
        let rig = scene();
        let mut service = rig.basic(vec![]);
        let tree = claim_clone(&rig, &mut service, "build", name);
        let checks = rig.path("home/checks");
        let card = format!("/cards/{name}");
        let api = serve_with(service, {
            let card = card.clone();
            move |req| {
                (req.path.ends_with(&card) && checks.is_file()).then(|| card_reply(name, changed))
            }
        });
        let script = HOLD_ORIGIN.replace("ls-remote --refs", check);
        let runner = rig.run_with(rig.git_wrapper(&api, &script), "1");
        until(|| rig.path("home/checks").exists().then_some(()));
        calls(&api, DEMAND, requests(&api, DEMAND).len() + 1);
        let before = requests(&api, &card).len();
        fs::write(rig.path("home/continue"), "").unwrap();
        calls(&api, &card, before + 1);
        swept(&rig);
        let stderr = text(&runner.stop()).1;
        assert!(tree.join(".git").exists(), "{name}: {stderr}");
        assert_eq!(
            fs::read_to_string(rig.path("home/checks"))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}

#[test]
fn early_dispatch_keeps_a_terminal_clone_from_another_lineage() {
    early_dispatch_during_publication("restored", "other", true);
}

#[test]
fn early_dispatch_keeps_a_reopened_clone() {
    early_dispatch_during_publication("submitted", "l-1", true);
}

#[test]
fn early_dispatch_keeps_a_clone_when_the_card_read_fails() {
    early_dispatch_during_publication("unreadable", "l-1", true);
}

#[test]
fn early_dispatch_removes_a_clone_still_terminal_in_the_same_lineage() {
    early_dispatch_during_publication("done", "l-1", false);
}

fn early_dispatch_during_publication(state: &'static str, lineage: &'static str, keep: bool) {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let tree = claim_clone(&rig, &mut service, "build", "done");
    let changed = rig.path("home/changed");
    let waiting = |req: &Request| req.path.starts_with(EVENTS_WAIT);
    let api = StandIn::start(move |req, _| {
        if waiting(req) {
            return (200, "true".into());
        }
        let updated = changed.exists();
        if updated && events_read(req) {
            let page = json!({"lineage":lineage,"page":"all","entries":service.events});
            return (200, page.to_string());
        }
        if req.path.ends_with("/cards/done") {
            return card_reply("done", if updated { state } else { "done" });
        }
        service.answer(req)
    });
    let hint = api.hold(1, waiting);
    let _next = api.hold(1, waiting);
    let began = Instant::now();
    let runner = rig.run_with(rig.git_wrapper(&api, HOLD_ORIGIN), "60");
    let checks = rig.path("home/checks");
    until(|| checks.is_file().then_some(()));
    let waits = calls(&api, EVENTS_WAIT, 1);
    assert_eq!(waits[0].path, format!("{EVENTS_WAIT}?after=4&lineage=l-1"));

    fs::write(rig.path("home/changed"), "").unwrap();
    hint.send(()).unwrap();
    calls(&api, DEMAND, 2);
    let waits = calls(&api, EVENTS_WAIT, 2);
    assert_eq!(
        waits[1].path,
        format!("{EVENTS_WAIT}?after=4&lineage={lineage}")
    );
    assert_eq!(requests(&api, "/cards/done").len(), 1);
    fs::write(rig.path("home/continue"), "").unwrap();
    swept(&rig);
    let stderr = text(&runner.stop()).1;
    assert!(began.elapsed() < Duration::from_secs(60), "{stderr}");
    assert_eq!(requests(&api, DEMAND).len(), 2, "{stderr}");
    assert_eq!(requests(&api, "/health").len(), 1, "{stderr}");
    assert_eq!(fs::read_to_string(checks).unwrap().lines().count(), 1);
    assert_eq!(tree.join(".git").is_dir(), keep, "{stderr}");
    assert_eq!(tree.join("source").is_file(), keep, "{stderr}");
    assert_eq!(requests(&api, "/cards/done").len(), 2, "{stderr}");
}

#[test]
fn a_named_run_waits_for_the_sweep_and_does_not_clean() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let done = claim_clone(&rig, &mut service, "build", "done");
    let api = serve(service);
    let mut state = rig.basic(vec![lane("build", &["A"], 0, 0)]);
    let spare = claim_clone(&rig, &mut state, "build", "spare");
    let named = named::serve(move |req| match req.path.as_str() {
        "/health" => named::health("0.2.11"),
        BOARD => named::live(json!([named::card("A", "build")])),
        _ => state.answer(req),
    });
    let command = rig.git_wrapper(&api, HOLD_ORIGIN);
    let mut other = rig.cmd(&named);
    let mut concurrent = rig.cmd(&named);
    for (key, value) in command.get_envs() {
        if key == "CM_TEST_REAL_GIT" {
            other.env(key, value.unwrap());
            concurrent.env(key, value.unwrap());
        }
    }
    let runner = rig.run_with(command, "60");
    until(|| rig.path("home/checks").exists().then_some(()));
    calls(&api, LOOP, 1);
    // Registration follows the cleanup attempt even when the first loop still owns reporting.
    let second = rig.run_with(concurrent, "60");
    calls(&named, UNREGISTERED, 1);
    calls(&named, EVENTS_WAIT, 1);
    second.stop();
    assert!(spare.join("cache/output").exists());
    // Only the held sweep should keep the motorcade waiting.
    wait_for_lock(&rig, "release.lock");
    let before = named.requests().len();
    let boards = requests(&named, BOARD).len();
    let active = rig.run_with_args(other, "1", &["--card", "A"]);
    until(|| rig.path("state/cm/demo/named.lock").exists().then_some(()));
    assert_eq!(named.requests().len(), before);
    assert!(matches!(
        fs::File::open(rig.path("state/cm/demo/passes.lock"))
            .unwrap()
            .try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    fs::write(rig.path("home/continue"), "").unwrap();
    calls(&named, BOARD, boards + 2);
    active.stop();
    let stderr = text(&runner.stop()).1;
    assert!(!done.join(".git").exists(), "{stderr}");
    assert!(spare.join("cache/output").exists());
    assert_eq!(
        fs::read_to_string(rig.path("home/checks"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[test]
fn a_stop_reaches_cleanup_while_registration_blocks_the_runtime_in_git() {
    let rig = scene();
    let mut service = rig.basic(vec![]);
    let done = claim_clone(&rig, &mut service, "build", "done");
    let api = serve(service);
    let script = HOLD_ORIGIN.to_owned()
        + r#"
case " $* " in
    *" fetch "*)
        if [ -f "$HOME/block-fetch" ]; then
            touch "$HOME/fetching"
            while [ -f "$HOME/block-fetch" ]; do sleep .05; done
        fi ;;
esac
"#;
    let runner = rig.run_with(rig.git_wrapper(&api, &script), "1");
    calls(&api, LOOP, 1);
    until(|| rig.path("home/checks").is_file().then_some(()));
    let block = rig.path("home/block-fetch");
    fs::write(&block, "").unwrap();
    until(|| rig.path("home/fetching").is_file().then_some(()));
    runner.signal("INT");
    fs::write(rig.path("home/continue"), "").unwrap();
    // A recheck would need the runtime, which cannot poll until fetch returns.
    wait_for_lock(&rig, "cleanup.lock");
    fs::remove_file(block).unwrap();
    let stderr = text(&runner.finish()).1;
    assert_eq!(requests(&api, "/cards/done").len(), 1, "{stderr}");
    assert!(done.join(".git").is_dir(), "{stderr}");
}

#[test]
fn a_stop_while_registration_waits_reaches_cleanup_before_the_reply() {
    for signal in ["INT", "TERM"] {
        let rig = scene();
        let mut service = rig.basic(vec![]);
        let trees = ["done", "judged"].map(|name| claim_clone(&rig, &mut service, "build", name));
        let api = serve(service);
        let reply = api.hold(1, |req| req.path == UNREGISTERED);
        let mut runner = rig.run_with(rig.git_wrapper(&api, HOLD_ORIGIN), "1");
        calls(&api, UNREGISTERED, 1);
        let checks = rig.path("home/checks");
        until(|| checks.is_file().then_some(()));
        runner.signal(signal);
        fs::write(rig.path("home/continue"), "").unwrap();
        // Wait for the sweep to finish while the pass is still in registration.
        wait_for_lock(&rig, "cleanup.lock");
        assert!(runner.running());
        assert_eq!(requests(&api, UNREGISTERED).len(), 1);
        reply.send(()).unwrap();
        let stderr = text(&runner.finish()).1;
        let checks = fs::read_to_string(checks).unwrap();
        assert_eq!(checks.lines().count(), 1, "{signal}: {stderr}");
        assert!(!alive(checks.trim()), "{signal}: {stderr}");
        assert!(
            trees.iter().all(|t| t.join(".git").is_dir()),
            "{signal}: {stderr}"
        );
    }
}

#[test]
fn a_pass_with_nothing_to_start_clears_clones_and_a_stop_ends_the_clearing() {
    stop_during_publication("INT", 1);
}

#[test]
fn drain_joins_the_sweep_before_the_last_pass() {
    stop_during_publication("TERM", 2);
}

fn stop_during_publication(signal: &str, passes: usize) {
    let rig = scene();
    let mut service = rig.basic(vec![lane("build", &[], 1, 0)]);
    let trees = ["done", "judged"].map(|name| claim_clone(&rig, &mut service, "build", name));
    let api = serve(service);
    let command = rig.git_wrapper(&api, HOLD_ORIGIN);
    let mut runner = rig.run_with(command, "60");
    until(|| rig.path("home/checks").is_file().then_some(()));
    calls(&api, LOOP, 1);
    runner.signal(signal);
    thread::sleep(Duration::from_millis(200));
    assert!(runner.running());
    fs::write(rig.path("home/continue"), "").unwrap();
    let stderr = text(&runner.finish()).1;
    let checks = fs::read_to_string(rig.path("home/checks")).unwrap();
    assert_eq!(checks.lines().count(), 1, "{stderr}");
    assert!(trees.iter().all(|t| t.join(".git").is_dir()), "{stderr}");
    assert!(!alive(checks.trim()), "{stderr}");
    assert_eq!(requests(&api, DEMAND).len(), passes, "{stderr}");
}

pub(super) fn alive(pid: &str) -> bool {
    Command::new("kill")
        .args(["-0", pid])
        .output()
        .unwrap()
        .status
        .success()
}
