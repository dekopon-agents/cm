use super::*;

const FILES: &str = r#"
[[files]]
source = "guides/agent.md"
destination = "~/.codex/AGENTS.md"
machines = ["desk", "other"]

[[files]]
source = "guides/agent.md"
destination = "~/workspace/AGENTS.md"
machines = ["desk"]

[[files]]
source = "guides/away.md"
destination = "~/away"
machines = ["other"]
"#;

pub(super) fn configure(rig: &Rig) {
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!("machine = 'desk'\n{settings}"));
    let config = rig.path("home/.config/cm");
    create(&config);
    fs::write(
        config.join("config.toml"),
        format!(
            "lanes = '{}'\nsettings = '{}'\n",
            rig.path(LANES).display(),
            rig.path("settings.toml").display()
        ),
    )
    .unwrap();
}

fn manual(rig: &Rig, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cm"))
        .current_dir(rig.dir.path())
        .env("HOME", rig.path("home"))
        .env_remove("XDG_CONFIG_HOME")
        .arg("instructions")
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn check_lists_all_drift_without_writing_and_only_main_can_authorize_replacement() {
    let rig = Rig::new();
    configure(&rig);
    let work = rig.path("cards/work");
    let table = format!(
        "{FILES}
[[files]]
source = 'guides/agent.md'
destination = '{}/login/CLAUDE.md'
machines = ['desk']
",
        rig.dir.path().display()
    );
    commit(
        &work,
        &[("instructions.toml", &table), ("guides/agent.md", "old\n")],
        "first",
    );
    commit(&work, &[("guides/agent.md", "new\n")], "second");
    let old = rig.path("home/workspace/AGENTS.md");
    let edit = rig.path("home/.codex/AGENTS.md");
    let missing = rig.path("login/CLAUDE.md");
    create(old.parent().unwrap());
    create(edit.parent().unwrap());
    fs::write(&old, "old\n").unwrap();
    fs::write(&edit, "old\r\n").unwrap();
    // Even an object in a local commit cannot prove these bytes came from main.
    fs::copy(&edit, work.join("edit")).unwrap();
    sh(&work, &["config", "core.autocrlf", "false"]);
    sh(&work, &["add", "edit"]);
    sh(&work, &["commit", "-qm", "unpublished"]);
    sh(&work, &["config", "core.autocrlf", "true"]);

    let check = manual(&rig, &["--check"]);
    let (out, err) = text(&check);
    assert_eq!(check.status.code(), Some(1), "{out} {err}");
    for file in [&old, &edit, &missing] {
        assert!(out.contains(file.to_str().unwrap()), "{out} {err}");
    }
    assert_eq!(out.lines().count(), 3);
    assert!(!rig.path("login").exists());
    assert_eq!(fs::read(&old).unwrap(), b"old\n");
    assert_eq!(fs::read(&edit).unwrap(), b"old\r\n");

    let laid = manual(&rig, &[]);
    let (out, err) = text(&laid);
    assert!(out.contains("kept local edit"), "{out} {err}");
    assert_eq!(fs::read(&old).unwrap(), b"new\n");
    assert_eq!(fs::read(&missing).unwrap(), b"new\n");
    assert_eq!(fs::read(&edit).unwrap(), b"old\r\n");
    assert!(!rig.path("home/away").exists());
    let again = manual(&rig, &["--check"]);
    assert_eq!(again.status.code(), Some(1));
    assert_eq!(
        text(&again).0,
        format!("{}: differs from main\n", edit.display())
    );
    fs::remove_file(&edit).unwrap();
    assert!(manual(&rig, &[]).status.success());
    assert_eq!(fs::read(&edit).unwrap(), b"new\n");
    let current = manual(&rig, &["--check"]);
    assert!(
        current.status.success() && current.stdout.is_empty(),
        "{:?}",
        text(&current)
    );
}

#[test]
fn only_a_committed_table_above_the_lane_folder_counts_and_bad_rows_are_reported_together() {
    let rig = Rig::new();
    configure(&rig);
    let work = rig.path("cards/work");
    create(&work.join("plan/epochs"));
    fs::write(work.join("plan/instructions.toml"), FILES).unwrap();
    let run = || {
        manual(
            &rig,
            &[
                "--lanes",
                "cards/work/plan/epochs/demo.toml",
                "--settings",
                "settings.toml",
            ],
        )
    };
    let no_table = run();
    assert!(no_table.status.success(), "{:?}", text(&no_table));
    assert!(!rig.path("home/.codex").exists());

    let invalid = format!(
        "{FILES}
[[files]]
source = '../escape'
destination = 'relative'
machines = []
[[files]]
renamed = 'file'
"
    );
    commit(
        &work,
        &[
            ("plan/instructions.toml", &invalid),
            ("guides/agent.md", "text"),
        ],
        "invalid",
    );
    let refused = run();
    let (_, err) = text(&refused);
    assert!(!refused.status.success());
    for problem in [
        "plan/instructions.toml",
        "source",
        "destination",
        "machine",
        "renamed",
    ] {
        assert!(err.contains(problem), "{err}");
    }
    assert!(!rig.path("home/.codex").exists());
    commit(&work, &[("plan/instructions.toml", FILES)], "valid");
    let laid = run();
    assert!(laid.status.success(), "{:?}", text(&laid));
    assert_eq!(
        fs::read(rig.path("home/.codex/AGENTS.md")).unwrap(),
        b"text"
    );
}

fn worker(rig: &Rig) {
    configure(rig);
    tool(
        &rig.path("bin"),
        "harness",
        &format!("cat \"$HOME/.codex/AGENTS.md\" >> \"$HOME/seen\"\n{HARNESS}"),
    );
}

#[test]
fn next_pass_updates_before_the_worker_from_remote_main_and_logs_an_edit_once() {
    let rig = Rig::new();
    worker(&rig);
    let work = rig.path("cards/work");
    let origin = rig.path("cards/origin.git");
    sh(
        rig.dir.path(),
        &["clone", "-q", origin.to_str().unwrap(), "publisher"],
    );
    let publisher = rig.path("publisher");
    sh(&publisher, &["config", "user.name", "t"]);
    sh(&publisher, &["config", "user.email", "t@example.invalid"]);
    commit(
        &publisher,
        &[("instructions.toml", FILES), ("guides/agent.md", "first\n")],
        "first",
    );
    fs::write(work.join("instructions.toml"), "files = []").unwrap();
    create(&rig.path("home/workspace"));
    let local = rig.path("home/workspace/AGENTS.md");
    fs::write(&local, "mine").unwrap();
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let first = Cell::new(true);
    let installed = rig.path("home/.codex/AGENTS.md");
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && first.replace(false) {
            assert_eq!(fs::read(&installed).unwrap(), b"first\n");
            commit(&publisher, &[("guides/agent.md", "second\n")], "second");
            return (200, json!({"lanes":[]}).to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 1);
    let (_, log) = text(&runner.stop());
    assert_eq!(fs::read(rig.path("home/seen")).unwrap(), b"second\n");
    assert_eq!(fs::read(&local).unwrap(), b"mine");
    assert_eq!(log.matches(local.to_str().unwrap()).count(), 1, "{log}");
    assert_eq!(
        fs::read_to_string(work.join("instructions.toml")).unwrap(),
        "files = []"
    );
}

#[test]
fn named_pass_lays_instructions_and_an_unreachable_origin_keeps_the_working_copy() {
    for offline in [false, true] {
        let rig = Rig::new();
        worker(&rig);
        let work = rig.path("cards/work");
        commit(
            &work,
            &[
                ("instructions.toml", FILES),
                ("guides/agent.md", "existing"),
            ],
            "first",
        );
        commit(&work, &[("guides/agent.md", "published")], "second");
        if offline {
            fs::rename(rig.path("cards/origin.git"), rig.path("offline")).unwrap();
            create(&rig.path("home/.codex"));
            fs::write(rig.path("home/.codex/AGENTS.md"), "existing").unwrap();
        }
        let state = rig.basic(vec![lane("build", &["A"], 1, 0)]);
        let finished = Cell::new(false);
        let api = named::serve(move |req| {
            match req.path.as_str() {
                "/health" => return named::health("0.2.11"),
                BOARD if !finished.get() => return named::live(json!([named::card("A", "build")])),
                p if p.ends_with("/asks") => finished.set(true),
                _ => {}
            }
            state.answer(req)
        });
        let out = rig
            .run_with_args(rig.cmd(&api), "1", &["--card", "A"])
            .finish();
        let (_, log) = text(&out);
        assert_eq!(
            fs::read_to_string(rig.path("home/seen")).unwrap(),
            if offline { "existing" } else { "published" },
            "{log}"
        );
        if offline {
            assert!(!rig.path("home/workspace").exists());
            fs::rename(rig.path("offline"), rig.path("cards/origin.git")).unwrap();
            assert!(manual(&rig, &[]).status.success());
            assert_eq!(
                fs::read(rig.path("home/.codex/AGENTS.md")).unwrap(),
                b"published"
            );
        }
        assert_eq!(
            log.contains("Starting with the files already here"),
            offline,
            "{log}"
        );
    }
}

#[test]
fn broken_source_and_destination_links_leave_the_existing_files_in_place() {
    use std::os::unix::fs::symlink;
    let rig = Rig::new();
    configure(&rig);
    let work = rig.path("cards/work");
    let table = FILES.replacen("guides/agent.md", "link", 1);
    symlink("guides/agent.md", work.join("link")).unwrap();
    commit(
        &work,
        &[
            ("instructions.toml", &table),
            ("guides/agent.md", "current"),
        ],
        "links",
    );
    let target = rig.path("home/workspace/AGENTS.md");
    create(target.parent().unwrap());
    symlink("missing", &target).unwrap();
    let out = manual(&rig, &[]);
    let (why, err) = text(&out);
    assert!(!out.status.success());
    for problem in ["link at", "workspace/AGENTS.md", "regular file"] {
        assert!(why.contains(problem), "{why} {err}");
    }
    assert!(target.is_symlink());
    assert!(!rig.path("home/.codex").exists());
}

#[test]
fn checking_a_shallow_checkout_leaves_its_history_and_refs_alone() {
    let rig = Rig::new();
    configure(&rig);
    let work = rig.path("cards/work");
    commit(
        &work,
        &[("instructions.toml", FILES), ("previous", "old")],
        "first",
    );
    fs::remove_file(work.join("previous")).unwrap();
    commit(&work, &[("guides/agent.md", "current")], "move and edit");
    sh(
        rig.dir.path(),
        &[
            "clone",
            "-q",
            "--depth=1",
            &format!("file://{}", rig.path("cards/origin.git").display()),
            "shallow",
        ],
    );
    let shallow = rig.path("shallow");
    let refs = sh(&shallow, &["for-each-ref"]);
    fs::write(shallow.join(".git/FETCH_HEAD"), "another fetch").unwrap();
    let local = rig.path("home/.codex/AGENTS.md");
    create(local.parent().unwrap());
    fs::write(&local, "old").unwrap();
    let out = manual(&rig, &["--lanes", "shallow/lanes.toml", "--check"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out).0.contains("differs from main"),
        "{:?}",
        text(&out)
    );
    assert_eq!(fs::read(&local).unwrap(), b"old");
    assert_eq!(
        sh(&shallow, &["rev-parse", "--is-shallow-repository"]),
        "true"
    );
    assert_eq!(sh(&shallow, &["for-each-ref"]), refs);
    assert_eq!(
        fs::read(shallow.join(".git/FETCH_HEAD")).unwrap(),
        b"another fetch"
    );
    let laid = manual(&rig, &["--lanes", "shallow/lanes.toml"]);
    assert!(laid.status.success(), "{:?}", text(&laid));
    assert_eq!(fs::read(local).unwrap(), b"current");
}
