//! What a worker leaves running ends with it, and nothing else does.

use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::process::{Child, Stdio};
use std::time::Duration;

/// Where [`stands_in`] writes what it started. Unset, it starts nothing.
const LEAVES: &str = "CM_TEST_LEAVES";

/// Runs [`stands_in`] in a session of its own, as Claude runs each shell command. Its mark is
/// that of a run inside the worker's, which is itself inside another.
const LEAVE: &str = r#"
mkdir "$TMPDIR/build" && echo data > "$TMPDIR/build/output" || exit 1
echo "$TMPDIR" > "$CM_TEST_LEAVES/temp"
echo "$CM_HARNESS_RUN" > "$CM_TEST_LEAVES/run"
CM_HARNESS_RUN="$CM_HARNESS_RUN/launch-3:1" perl -MPOSIX -e 'POSIX::setsid() >= 0 or die $!; exec @ARGV or die $!' \
    "$STANDS_IN" --exact leftovers::stands_in --ignored </dev/null >/dev/null 2>&1 &
while ! [ -e "$CM_TEST_LEAVES/ready" ]; do kill -0 $! || exit 1; sleep 0.01; done
"#;

/// A program whose environment a Mac shows, which it does not for those in `/bin`.
#[test]
#[ignore = "the tests below run it as a process a worker left"]
#[allow(clippy::zombie_processes, reason = "left running on purpose")]
fn stands_in() {
    if let Some(dir) = std::env::var_os(LEAVES).map(PathBuf::from) {
        let start = |command: &mut Command, name: &str| {
            let child = command.stdin(Stdio::null()).spawn().unwrap();
            std::fs::write(dir.join(name), child.id().to_string()).unwrap();
        };
        std::fs::write(dir.join("child"), std::process::id().to_string()).unwrap();
        start(Command::new("/bin/sleep").arg("60"), "grandchild");
        let tmp = std::env::temp_dir();
        assert_eq!(tmp.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert!(tmp.join("build/output").is_file());
        if !dir.join("shared").exists() {
            for i in 0..6000 {
                std::fs::write(tmp.join("writing"), "data").unwrap();
                if i == 0 {
                    std::fs::write(dir.join("ready"), "").unwrap();
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            return;
        }
        for (name, program, args) in [
            ("kache", "/opt/kache/bin/kache-engine", ["daemon", "run"]),
            ("git", "git", ["fsmonitor--daemon", "run"]),
        ] {
            // The shell takes the first argument for its script.
            let script = format!("/bin/sleep 60 & echo $! > {name}.child; wait");
            std::fs::write(dir.join(args[0]), script).unwrap();
            let mut shared = Command::new("/bin/sh");
            shared.arg0(program).args(args).current_dir(&dir);
            start(shared.process_group(0), name);
            let child = dir.join(format!("{name}.child"));
            assert!(wait_for(30, || {
                std::fs::read_to_string(&child).is_ok_and(|pid| pid.ends_with('\n'))
            }));
        }
        std::fs::write(dir.join("ready"), "").unwrap();
    }
    std::thread::sleep(Duration::from_secs(60));
}

fn alive(pid: &str) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", pid.trim()])
        .output()
        .unwrap();
    let state = String::from_utf8(out.stdout).unwrap();
    !state.trim().is_empty() && !state.trim_start().starts_with('Z')
}

/// Ended with the test, however that ends.
struct Bystander(Child);

impl Bystander {
    fn new(run: Option<&str>) -> Self {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "leftovers::stands_in", "--ignored"])
            .env_remove(LEAVES)
            .env_remove("CM_HARNESS_RUN")
            .stdout(Stdio::null());
        if let Some(run) = run {
            command.env("CM_HARNESS_RUN", run);
        }
        Self(command.spawn().unwrap())
    }
}

impl Drop for Bystander {
    fn drop(&mut self) {
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

/// Runs `cm work` over a worker that leaves processes and then does `last`, and checks what
/// lives on.
fn ends_what_it_left(last: &str) {
    for shared in [false, true] {
        check_worker(last, shared);
    }
}

fn check_worker(last: &str, shared: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    if shared {
        std::fs::write(dir.path().join("shared"), "").unwrap();
    }
    let status = dir.path().join("launch-1.setup.json");
    let mut bystanders = [
        Bystander::new(None),
        // Another run given the same launch id by hand.
        Bystander::new(Some("launch-1:0123456789abcdef0123456789abcdef")),
        Bystander::new(Some("launch-2:0123456789abcdef0123456789abcdef")),
    ];
    let out = cm_work(
        &[],
        (&api.url, &tokens),
        &work,
        "lane-a",
        &["--setup-status", status.to_str().unwrap()],
    )
    .env("STANDS_IN", std::env::current_exe().unwrap())
    .env(LEAVES, dir.path())
    .env("TMPDIR", dir.path())
    .env("CM_HARNESS_RUN", "launch-0:1")
    .env("CANCEL", status.with_extension("cancelled"))
    .env("CM_TEST_LEASE_CUTOFF", dir.path().join("cutoff"))
    .env("CM_TEST_GRACE_MS", "200")
    .args(["sh", "-c", &format!("{LEAVE}{last}")])
    .output()
    .unwrap();
    let stderr = text(&out).1;
    let read = |name: &str| std::fs::read_to_string(dir.path().join(name)).unwrap();
    let ended = ["child", "grandchild"].map(|name| (name, !alive(&read(name))));
    let tmp = PathBuf::from(read("temp").trim_end());
    let kept = shared.then(|| {
        ["kache", "kache.child", "git", "git.child"].map(|name| (name, alive(&read(name))))
    });
    for name in ["child", "kache", "git"]
        .into_iter()
        .filter(|name| *name == "child" || shared)
    {
        // Each leads a group. One that has ended has none left to signal.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", read(name))])
            .output();
    }
    assert!(out.status.success(), "{stderr}");
    assert!(ended.iter().all(|(_, gone)| *gone), "{ended:?}: {stderr}");
    let suffix = tmp
        .strip_prefix(dir.path())
        .unwrap()
        .as_os_str()
        .as_encoded_bytes();
    assert!(suffix.is_ascii() && suffix.len() < 12, "{tmp:?}");
    if let Some(kept) = kept {
        assert!(kept.iter().all(|(_, alive)| *alive), "{kept:?}: {stderr}");
        assert!(tmp.read_dir().unwrap().next().is_none(), "{tmp:?}");
    } else {
        assert!(!tmp.try_exists().unwrap(), "{tmp:?}: {stderr}");
    }
    for bystander in &mut bystanders {
        assert!(bystander.0.try_wait().unwrap().is_none(), "{stderr}");
    }
    assert!(
        read("run").starts_with("launch-0:1/launch-1:"),
        "{}",
        read("run")
    );
    let said: Vec<_> = stderr
        .lines()
        .filter(|l| l.contains("left running"))
        .collect();
    let [line] = said[..] else { panic!("{stderr}") };
    let names = line
        .strip_prefix(
            "cm work: launch launch-1, card card-1: ended 2 processes the agent left running: ",
        )
        .unwrap_or_else(|| panic!("{line}"));
    assert!(names.split(", ").any(|name| name == "sleep"), "{line}");
}

#[test]
fn read_only_fixtures_are_cleaned_only_for_the_matching_run() {
    let run = |last: &str| {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let script = format!(
            r#"
set -eu
printf %s "$TMPDIR" > .cm/temp
mkdir -p "$TMPDIR/build/cache"
touch "$TMPDIR/build/cache/output" "$TMPDIR/build/sibling"
chmod 555 "$TMPDIR/build/cache"
{last}
echo '{{"ask":"decision"}}' > .cm/result.json
"#
        );
        let mut worker = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
            .env("TMPDIR", dir.path())
            .args(["sh", "-c", &script])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        while worker.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(60) {
                worker.kill().unwrap();
                worker.wait().unwrap();
                panic!("worker stuck in cleanup");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let out = worker.wait_with_output().unwrap();
        let stderr = text(&out).1;
        assert!(out.status.success(), "{stderr}");
        let tmp = PathBuf::from(fs::read_to_string(work.join(".cm/temp")).unwrap());
        (dir, tmp, stderr)
    };
    let mode = |path: &Path| path.metadata().unwrap().permissions().mode() & 0o777;

    let (_dir, tmp, _) = run(
        r#"echo '{"mark":"other","shared":[],"contents":"Worker"}' > "$TMPDIR/../cm-harness-run""#,
    );
    let cache = tmp.join("build/cache");
    assert_eq!(mode(&cache), 0o555);
    assert!(cache.join("output").is_file() && tmp.join("build/sibling").is_file());
    fs::set_permissions(cache, fs::Permissions::from_mode(0o755)).unwrap();

    // Removing t needs write access outside it. Leave that for a later pass.
    let (_dir, tmp, stderr) = run(r#"chmod 500 "$TMPDIR/..""#);
    let root = tmp.parent().unwrap();
    assert_eq!(mode(root), 0o500);
    fs::set_permissions(root, fs::Permissions::from_mode(0o700)).unwrap();
    let marker = fs::read(root.join("cm-harness-run")).unwrap();
    let owner: Value = serde_json::from_slice(&marker).unwrap();
    assert_eq!(owner["contents"], "Worker");
    assert!(
        stderr.contains("cleaning ") && stderr.contains("Permission denied"),
        "{stderr}"
    );

    let (_dir, tmp, stderr) = run(":");
    assert!(!tmp.parent().unwrap().try_exists().unwrap(), "{stderr}");
}

#[test]
fn a_temporary_folder_failure_is_a_failed_start() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let root = work.join("src.txt");
    let out = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
        .env("TMPDIR", &root)
        .arg("true")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains(root.to_str().unwrap()),
        "{:?}",
        text(&out)
    );
    assert_eq!(attempts(&tokens.join("state"))[0]["status"], "spawn_failed");
}

#[test]
fn what_a_worker_left_ends_when_it_exits() {
    ends_what_it_left(r#"echo '{"ask":"decision"}' > .cm/result.json"#);
}

#[cfg(debug_assertions)]
#[test]
fn what_a_worker_left_ends_when_its_lease_runs_out() {
    ends_what_it_left(r#": > "$CM_TEST_LEASE_CUTOFF"; exec sleep 60"#);
}

#[test]
fn what_a_worker_left_ends_when_its_card_is_cancelled() {
    ends_what_it_left(r#": > "$CANCEL"; exec sleep 60"#);
}

/// A Mac shows no environment for either program here, and the parent has gone before the
/// worker has: only the group cm saw while it ran leads to the child.
#[test]
fn an_orphan_whose_mark_is_hidden_ends_with_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = r#"
perl -MPOSIX -e 'POSIX::setsid() >= 0 or die $!; exec @ARGV or die $!' \
    /bin/sh -c '/bin/sleep 60 & echo $! > .cm/orphan; /bin/sleep 2' </dev/null >/dev/null 2>&1
echo '{"ask":"decision"}' > .cm/result.json"#;
    let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
    let orphan = std::fs::read_to_string(work.join(".cm/orphan")).unwrap();
    let left = alive(&orphan);
    if left {
        Command::new("kill").arg(orphan.trim()).status().unwrap();
    }
    let stderr = text(&out).1;
    assert!(!left, "{stderr}");
    assert!(
        stderr.contains(": ended 1 process the agent left running: sleep\n"),
        "{stderr}"
    );
}

#[test]
fn a_worker_that_left_nothing_is_not_mentioned() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let script = r#"sleep 0.5; echo '{"ask":"decision"}' > .cm/result.json"#;
    let out = run((&api.url, &tokens), &work, "lane-a", &[], script, &[], None);
    let stderr = text(&out).1;
    assert!(out.status.success(), "{stderr}");
    assert!(!stderr.contains("the agent left"), "{stderr}");
}
