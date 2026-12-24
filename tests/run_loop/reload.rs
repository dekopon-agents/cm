use super::*;

const CHECKOUT: &str = "loop source";

// The fixture origin starts at the binary's actual build commit. No remote
// service, branch name or developer Git identity is needed.
fn checkout(rig: &Rig) -> PathBuf {
    let dir = rig.dir.path();
    let source = format!("file://{}", env!("CARGO_MANIFEST_DIR"));
    sh(dir, &["clone", "-q", "--depth=1", &source, "upstream"]);
    let upstream = rig.path("upstream");
    sh(&upstream, &["checkout", "-q", "-B", "main"]);
    sh(&upstream, &["config", "user.name", "test"]);
    sh(&upstream, &["config", "user.email", "t@example.invalid"]);
    sh(
        dir,
        &["clone", "-q", "--no-hardlinks", "upstream", CHECKOUT],
    );
    upstream
}

fn advance(upstream: &Path) -> String {
    sh(upstream, &["commit", "--allow-empty", "-qm", "next"]);
    sh(upstream, &["rev-parse", "HEAD"])
}

fn start(rig: &Rig, api: &StandIn, every: &str, cargo: &str) -> Runner {
    tool(&rig.path("bin"), "cargo", cargo);
    let mut cmd = rig.cmd(api);
    cmd.env("TEST_CM", env!("CARGO_BIN_EXE_cm"));
    rig.run_with_args(cmd, every, &["--reload-from", CHECKOUT])
}

const BUILD: &str = r#"
set -eu
[ "$*" = "build --release --locked" ]
git rev-parse HEAD >> "$HOME/builds"
if [ -f "$HOME/fail" ]; then
    echo "compile failed" >&2
    exit 7
fi
mkdir -p target/release
tip=$(git rev-parse HEAD)
cat > target/release/cm <<SCRIPT
#!/bin/sh
if [ "\$1" = "--version" ]; then
    echo 'cm next (commit $tip)'
    exit 0
fi
if [ "\$1" = "api" ]; then
    exec "\$TEST_CM" "\$@"
fi
printf '%s\n' '$tip' "\$\$" "\$0" "\$@" > "\$HOME/reloaded"
exec "\$TEST_CM" "\$@"
SCRIPT
chmod +x target/release/cm
"#;

#[test]
fn a_failed_build_retries_the_same_tip_and_execs_a_copy_with_the_original_arguments() {
    let rig = Rig::new();
    let upstream = checkout(&rig);
    let api = rig.basic(vec![]).serve();
    fs::write(rig.path("home/fail"), "").unwrap();
    let runner = start(&rig, &api, "1", BUILD);
    let pid = runner.0.as_ref().unwrap().id();
    calls(&api, "/health", 2);
    assert!(!rig.path("home/builds").exists());
    let tip = advance(&upstream);
    let builds = || fs::read_to_string(rig.path("home/builds")).unwrap_or_default();
    until(|| (builds().lines().count() >= 2).then_some(()));
    assert_eq!(sh(&rig.path(CHECKOUT), &["rev-parse", "HEAD"]), tip);
    assert!(!rig.path("home/reloaded").exists());
    let passes = requests(&api, "/health").len();
    fs::remove_file(rig.path("home/fail")).unwrap();
    calls(&api, "/health", passes + 2);
    let (_, log) = text(&runner.stop());
    assert_eq!(log.matches("compile failed").count(), 1, "{log}");
    assert!(log.contains(&format!("reloading at commit {tip}")), "{log}");
    assert!(builds().lines().all(|built| built == tip));
    let args = fs::read_to_string(rig.path("home/reloaded")).unwrap();
    let lines: Vec<_> = args.lines().collect();
    assert_eq!(lines[0], tip);
    assert_eq!(lines[1], pid.to_string());
    assert!(lines[2].ends_with("cm-loop/b/cm"));
    let artifact = rig.path(CHECKOUT).join("target/release/cm");
    assert_ne!(
        fs::metadata(lines[2]).unwrap().ino(),
        fs::metadata(artifact).unwrap().ino()
    );
    assert_eq!(
        &lines[3..],
        &[
            "--epoch",
            "demo",
            "run",
            "--loop",
            "--every",
            "1",
            "--key",
            rig.key.to_str().unwrap(),
            "--lanes",
            "lanes.toml",
            "--settings",
            "settings.toml",
            "--reload-from",
            CHECKOUT,
        ]
    );
}

#[test]
fn a_client_the_live_api_refuses_is_kept_out_until_the_api_moves() {
    let rig = Rig::new();
    let upstream = checkout(&rig);
    // The deployed API leaves out a property this cm requires, as cm-api 0.2.6 did for a
    // client that required `claim`.
    let mut deployed: Value = serde_json::from_str(DOCUMENT).unwrap();
    let view = &mut deployed["components"]["schemas"]["StateView_ClaimView"];
    view["properties"].as_object_mut().unwrap().remove("launch");
    view["required"] = json!(["kind", "generation", "cut"]);
    let moved = rig.path("home/api-moved");
    let stand_in = rig.basic(vec![]);
    let flag = moved.clone();
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/openapi.json" if !flag.exists() => (200, deployed.to_string()),
        _ => stand_in.answer(req),
    });
    let runner = start(&rig, &api, "1", BUILD);
    let pid = runner.0.as_ref().unwrap().id();
    calls(&api, "/health", 2);
    let tip = advance(&upstream);
    let builds = || fs::read_to_string(rig.path("home/builds")).unwrap_or_default();
    until(|| (builds().lines().count() >= 3).then_some(()));
    assert!(!rig.path("home/reloaded").exists());
    let ps = Command::new("ps")
        .args(["-ww", "-p", &pid.to_string(), "-o", "command="])
        .output()
        .unwrap();
    assert!(text(&ps).0.contains("cm-loop/a/cm"), "{:?}", text(&ps));
    fs::write(&moved, "").unwrap();
    until(|| rig.path("home/reloaded").exists().then_some(()));
    calls(&api, "/health", requests(&api, "/health").len() + 1);
    let (_, log) = text(&runner.stop());
    assert_eq!(log.matches("reload failed").count(), 1, "{log}");
    logging::has(
        &log,
        &[
            "reload failed",
            "cm api check",
            "StateView_ClaimView: this cm requires `launch`",
            "Keeping this version",
        ],
    );
    assert!(log.contains(&format!("reloading at commit {tip}")), "{log}");
}

#[test]
fn a_worker_survives_exec_and_is_reaped_by_the_new_loop() {
    let rig = Rig::new();
    let upstream = checkout(&rig);
    advance(&upstream);
    tool(
        &rig.path("bin"),
        "harness",
        &format!("echo \"$PPID\" > \"$HOME/worker-pid\"\n{HARNESS}"),
    );
    fs::write(rig.path("home/hold-worker"), "").unwrap();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    // Pause the first build until the old worker is running. After exec the
    // stub delegates to the original cm, so make subsequent builds fail.
    let runner = start(
        &rig,
        &api,
        "60",
        &format!(
            r#"
        for i in $(seq 1 600); do
            if [ -f "$HOME/ready" ]; then break; fi
            sleep .05
        done
        if [ -f "$HOME/reloaded" ]; then exit 1; fi
        {BUILD}"#
        ),
    );
    let claim = calls(&api, "/claims", 1)[0].json();
    let launch = claim["launch"].as_str().unwrap();
    let ready = rig.path(&format!("trees/build/{launch}/worker-ready"));
    until(|| ready.exists().then_some(()));
    let worker = fs::read_to_string(rig.path("home/worker-pid")).unwrap();
    let inspect = || {
        Command::new("ps")
            .args(["-ww", "-p", worker.trim(), "-o", "ppid=,command="])
            .output()
            .unwrap()
    };
    let info = text(&inspect()).0;
    assert_eq!(
        info.split_whitespace().next(),
        Some(runner.0.as_ref().unwrap().id().to_string().as_str())
    );
    assert!(info.contains("cm-loop/a/cm"), "{info}");
    fs::write(rig.path("home/ready"), "").unwrap();
    calls(&api, "/health", 2);
    assert!(rig.path("home/reloaded").exists());
    assert!(requests(&api, "/asks").is_empty());
    fs::write(rig.path("home/let-worker-finish"), "").unwrap();
    calls(&api, "/asks", 1);
    until(|| (inspect().status.code() == Some(1)).then_some(()));
    runner.stop();
    assert_eq!(requests(&api, "/starts").len(), 1);
}

#[test]
fn interrupt_during_build_stops_the_build_without_exec() {
    let rig = Rig::new();
    let upstream = checkout(&rig);
    advance(&upstream);
    let api = rig.basic(vec![]).serve();
    // Short sleeps: a shell runs its trap once the command it waits for ends, and one that is
    // just starting can miss the signal. macOS's `sh` can miss it in `wait` too.
    let runner = start(
        &rig,
        &api,
        "60",
        r#"
        trap 'touch "$HOME/stopped"; exit 1' TERM
        touch "$HOME/building"
        for i in $(seq 1 300); do sleep .05; done
    "#,
    );
    until(|| rig.path("home/building").exists().then_some(()));
    let (_, log) = text(&runner.stop());
    assert!(rig.path("home/stopped").exists(), "{log}");
    assert!(!log.contains("reloading at commit"), "{log}");
    assert!(!log.contains("retrying next pass"), "{log}");
    assert_eq!(requests(&api, "/health").len(), 1);
}

#[test]
fn fetch_and_dirty_checkout_failures_keep_the_old_loop_running() {
    let rig = Rig::new();
    let upstream = checkout(&rig);
    let dir = rig.path(CHECKOUT);
    let before = sh(&dir, &["rev-parse", "HEAD"]);
    advance(&upstream);
    let readme = dir.join("README.md");
    fs::write(&readme, "local work").unwrap();
    sh(&dir, &["remote", "set-url", "origin", "../missing"]);
    let api = rig.basic(vec![]).serve();
    let runner = start(&rig, &api, "1", BUILD);
    calls(&api, "/health", 3);
    sh(&dir, &["remote", "set-url", "origin", "../upstream"]);
    calls(&api, "/health", 6);
    let (_, log) = text(&runner.stop());
    assert_eq!(log.matches("reload failed").count(), 2, "{log}");
    assert_eq!(log.matches("has local changes").count(), 1, "{log}");
    assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), before);
    assert_eq!(fs::read_to_string(readme).unwrap(), "local work");
    assert!(!rig.path("home/builds").exists());
}

#[test]
fn a_stale_artifact_and_a_failed_exec_leave_the_active_copy_usable() {
    let rig = Rig::new();
    let upstream = checkout(&rig);
    let tip = advance(&upstream);
    let api = rig.basic(vec![]).serve();
    let runner = start(
        &rig,
        &api,
        "1",
        r#"
        set -eu
        mkdir -p target/release
        if [ ! -f "$HOME/stale" ]; then
            cp "$TEST_CM" target/release/cm
            touch "$HOME/stale"
        else
            # Make the copy disappear between a successful probe and exec.
            tip=$(git rev-parse HEAD)
            cat > target/release/cm <<SCRIPT
#!/bin/sh
if [ "\$1" = "--version" ]; then
    echo 'cm next (commit $tip)'
else
    rm "\$0"
fi
SCRIPT
            chmod +x target/release/cm
        fi
    "#,
    );
    calls(&api, "/health", 4);
    let (_, log) = text(&runner.stop());
    assert!(log.contains(&format!("expected commit {tip}")), "{log}");
    assert_eq!(log.matches("reload failed").count(), 2, "{log}");
    assert_eq!(log.matches("reloading at commit").count(), 1, "{log}");
    logging::has(
        &log,
        &["reload failed", "cm-loop/b/cm", "No such file or directory"],
    );
    assert!(rig.path(CHECKOUT).join("target/cm-loop/a/cm").is_file());
}

#[test]
fn a_diverged_checkout_cannot_supply_a_release() {
    let rig = Rig::new();
    let upstream = checkout(&rig);
    let dir = rig.path(CHECKOUT);
    sh(
        &dir,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "local",
        ],
    );
    let local = sh(&dir, &["rev-parse", "HEAD"]);
    advance(&upstream);
    let api = rig.basic(vec![]).serve();
    let runner = start(&rig, &api, "1", BUILD);
    calls(&api, "/health", 3);
    let (_, log) = text(&runner.stop());
    assert_eq!(log.matches("reload failed").count(), 1, "{log}");
    assert!(log.contains("--ff-only"), "{log}");
    assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), local);
    assert!(!rig.path("home/builds").exists());
}

#[test]
fn unrelated_main_is_not_a_newer_build() {
    let rig = Rig::new();
    let upstream = checkout(&rig);
    let dir = rig.path(CHECKOUT);
    let before = sh(&dir, &["rev-parse", "HEAD"]);
    sh(&upstream, &["checkout", "-q", "--orphan", "unrelated"]);
    let other = advance(&upstream);
    sh(&upstream, &["update-ref", "refs/heads/main", &other]);
    let api = rig.basic(vec![]).serve();
    let runner = start(&rig, &api, "1", BUILD);
    calls(&api, "/health", 2);
    let (_, log) = text(&runner.stop());
    assert_eq!(sh(&dir, &["rev-parse", "origin/main"]), other);
    assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), before);
    assert!(!log.contains("reload failed"), "{log}");
    assert!(!rig.path("home/builds").exists());
}
