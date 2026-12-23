use super::*;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::Stdio;

// Keep the group forking when it is swept, with a steady live count.
const FORKERS: &str = r#"
fork_workers() {
    for i in 1 2 3; do
        (while :; do sleep 1 & sleep 0.05; done) </dev/null >/dev/null 2>&1 &
    done
}
"#;

/// The grace, in milliseconds, of a test whose worker has to finish its TERM handler within it,
/// on a machine with every core busy. The handler starts no process: there, that alone can take
/// longer.
#[cfg(debug_assertions)]
const HANDLED: &str = "2500";

fn live_group(group: &str) -> Vec<String> {
    let out = Command::new("ps")
        .args(["-axo", "pgid=,stat=,pid="])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (pgid, state, pid) = (fields.next()?, fields.next()?, fields.next()?);
            (pgid == group && !state.starts_with('Z')).then(|| pid.to_owned())
        })
        .collect()
}

fn group_of(pid: &str) -> String {
    let out = Command::new("ps")
        .args(["-o", "pgid=", "-p", pid.trim()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn assert_group_ended(group: &str) {
    let gone = wait_for(1, || live_group(group).is_empty());
    let survivors = live_group(group);
    if !gone || !survivors.is_empty() {
        // A failing test also needs to sweep, since a forker may still be live.
        let _ = wait_for(2, || {
            for pid in live_group(group) {
                Command::new("kill").args(["-KILL", &pid]).output().unwrap();
            }
            live_group(group).is_empty()
        });
        panic!("live processes in group {group} after cleanup: {survivors:?}");
    }
}

#[test]
fn sigkill_repeatedly_removes_a_forking_harness_group() {
    let script = format!(
        r#"{FORKERS}
fork_workers
echo $$ > .cm/harness-pid
sleep 30
"#
    );
    for trial in 0..32 {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let mut cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
            .args(["sh", "-c", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let group = running_group(&mut cm, &work);
        let before = (trial == 0).then(|| attempts(&tokens.join("state")));
        let forking = wait_for(3, || live_group(&group).len() >= 6);
        std::thread::sleep(std::time::Duration::from_millis(2 * trial));
        cm.kill().unwrap();
        assert_eq!(cm.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert_group_ended(&group);
        assert!(forking, "the harness never forked grandchildren");
        assert!(results(&api).is_empty());
        if let Some(before) = before {
            assert_eq!(before.len(), 1);
            assert_eq!(before[0]["status"], "running");
            let after = attempts(&tokens.join("state"));
            assert_eq!(after.len(), 1);
            assert_eq!(after[0]["attempt"], before[0]["attempt"]);
            assert_eq!(after[0]["status"], "interrupted");
            assert!(after[0]["ended_at"].is_null());
            assert!(!tokens.join("state/cm/spend.jsonl").exists());
        }
    }
}

#[cfg(target_os = "macos")]
#[test]
fn killing_cm_by_name_still_removes_the_harness_group() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let name = format!("cm-{}", dir.path().file_name().unwrap().to_str().unwrap());
    let binary = dir.path().join(&name);
    std::fs::copy(env!("CARGO_BIN_EXE_cm"), &binary).unwrap();
    let template = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[]);
    let script = format!(
        r#"{FORKERS}
fork_workers
echo $$ > .cm/harness-pid
sleep 30
"#
    );
    for _ in 0..8 {
        let pid = work.join(".cm/harness-pid");
        let mut cm = Command::new(&binary)
            .args(template.get_args())
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", &tokens)
            .env("XDG_STATE_HOME", tokens.join("state"))
            .args(["sh", "-c", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let group = running_group(&mut cm, &work);
        let forking = wait_for(3, || live_group(&group).len() >= 6);
        let killed = Command::new("/usr/bin/killall")
            .args(["-9", &name])
            .status()
            .unwrap();
        if !killed.success() {
            cm.kill().unwrap();
        }
        assert_eq!(cm.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert_group_ended(&group);
        assert!(forking, "the harness never forked grandchildren");
        assert!(killed.success());
        std::fs::remove_file(pid).unwrap();
    }
    assert!(results(&api).is_empty());
}

fn running_group(cm: &mut std::process::Child, work: &Path) -> String {
    group_of(&wait_for_worker(cm, &work.join(".cm/harness-pid")))
}

fn watcher_of(owner: u32, group: &str) -> String {
    let out = Command::new("ps")
        .args(["-axo", "pid=,ppid=,pgid="])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let owner = owner.to_string();
    let stdout = String::from_utf8(out.stdout).unwrap();
    let mut watchers = stdout.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let (pid, parent, pgid) = (fields.next()?, fields.next()?, fields.next()?);
        (parent == owner && pid == pgid && pgid != group).then_some(pid)
    });
    let watcher = watchers
        .next()
        .expect("cm's child outside the harness group");
    assert!(watchers.next().is_none());
    watcher.to_owned()
}

#[test]
fn killing_cm_by_command_line_still_removes_the_harness_group() {
    // The shell and its child stay in the harness group. Only the watcher
    // can clean them up after the fixture dies.
    let script = "sleep 30 & echo $$ > .cm/harness-pid; wait";
    for pattern in ["cm", "(^|[^[:alnum:]_])cm([^[:alnum:]_]|$)"] {
        for _ in 0..4 {
            let dir = tempfile::tempdir().unwrap();
            let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
            let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
            let mut cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
                .process_group(0)
                .args(["sh", "-c", script])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let group = running_group(&mut cm, &work);
            let owner = cm.id().to_string();
            assert_eq!(group_of(&owner), owner);
            assert_ne!(group, owner);
            let watcher = watcher_of(cm.id(), &group);
            // Never target the test runner, an unrelated cm, or the harness itself.
            let killed = Command::new("pkill")
                .args(["-9", "-f", "-g", &format!("{owner},{watcher}"), pattern])
                .status()
                .unwrap();
            if !killed.success() {
                cm.kill().unwrap();
            }
            assert_eq!(cm.wait().unwrap().signal(), Some(libc::SIGKILL));
            assert_group_ended(&group);
            assert!(killed.success(), "pkill pattern {pattern}");
            assert!(results(&api).is_empty());
        }
    }
}

// The debug trigger advances supervision to the cutoff. The release still names the claim's
// actual cutoff. `cutoff_lets_the_harness_handle_term_then_kills_its_group` keeps the real
// five-second grace, and the rest set `CM_TEST_GRACE_MS`.
fn trigger_cutoff(path: &Path) -> u64 {
    let cutoff = now();
    std::fs::write(path, []).unwrap();
    cutoff
}

#[test]
fn watcher_death_still_cleans_up_at_exit_and_cutoff() {
    // A surviving descendant could keep a pipe open past the test's bound.
    // Include diagnostics even if cm fails before the worker starts.
    struct Stderr(PathBuf);
    impl Drop for Stderr {
        fn drop(&mut self) {
            if std::thread::panicking() {
                match std::fs::read(&self.0) {
                    Ok(bytes) => eprintln!("cm stderr: {}", String::from_utf8_lossy(&bytes)),
                    Err(error) => eprintln!("reading cm stderr: {error}"),
                }
            }
        }
    }

    std::thread::scope(|scope| {
        for cut in [
            false,
            #[cfg(debug_assertions)]
            true,
        ] {
            scope.spawn(move || {
                let dir = tempfile::tempdir().unwrap();
                let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
                let script = r#"
trap '' TERM
sleep 30 </dev/null >/dev/null 2>&1 &
echo $$ > .cm/harness-pid
while [ ! -e .cm/exit ] && kill -0 "$!" 2>/dev/null; do sleep 0.03; done
"#;
                let trigger = dir.path().join("cutoff");
                let stderr = Stderr(dir.path().join("stderr"));
                let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
                let mut cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
                    .env("CM_TEST_LEASE_CUTOFF", &trigger)
                    .env("CM_TEST_GRACE_MS", "1000")
                    .args(["sh", "-c", script])
                    .stdout(Stdio::null())
                    .stderr(std::fs::File::create(&stderr.0).unwrap())
                    .spawn()
                    .unwrap();
                let group = running_group(&mut cm, &work);
                let watcher = watcher_of(cm.id(), &group);
                let killed = Command::new("kill")
                    .args(["-KILL", &watcher])
                    .status()
                    .unwrap();
                assert!(killed.success());
                let cutoff = if cut {
                    Some(trigger_cutoff(&trigger))
                } else {
                    std::fs::write(work.join(".cm/exit"), []).unwrap();
                    None
                };
                let start = std::time::Instant::now();
                let bound = std::time::Duration::from_secs(if cut { 14 } else { 3 });
                let mut finished = cm.try_wait().unwrap().is_some();
                while !finished && start.elapsed() < bound {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    finished = cm.try_wait().unwrap().is_some();
                }
                if !finished {
                    cm.kill().unwrap();
                }
                let status = cm.wait().unwrap();
                assert_group_ended(&group);
                assert!(finished && status.success(), "cutoff {cut}, {status}");
                let sent = results(&api);
                assert_eq!(sent.len(), 1);
                assert!(sent[0].path.ends_with("/release"));
                let body = sent[0].json();
                let reason = body["reason"].as_str().unwrap();
                assert_eq!(
                    reason.contains("lease had ten minutes left"),
                    cut,
                    "{reason}"
                );
                if let Some(cutoff) = cutoff {
                    assert!(now() <= cutoff + 8);
                }
            });
        }
    });
}

#[cfg(debug_assertions)]
#[test]
fn cutoff_lets_the_harness_handle_term_then_kills_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let command = dir.path().join("cutoff-worker");
    let usage = r#"{"usage":{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4}}"#;
    let grace_usage = r#"{"session_id":"late","usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}}"#;
    let session = r#"{"type":"system","subtype":"init","session_id":"early"}"#;
    executable(
        &command,
        &format!(
            r#"#!/bin/sh
handle_term() {{
    printf '%s\n' '{grace_usage}'
    date +%s > .cm/term
    echo handled >> .cm/term
    exit 0
}}
trap handle_term TERM
sh -c 'trap "" TERM; echo $$ > .cm/ignores-term; exec sleep 30' &
while [ ! -s .cm/ignores-term ]; do sleep 0.02; done
printf '%s\n' '{session}' '{usage}'
echo 'before cutoff' >&2
echo $$ > .cm/harness-pid
wait
"#
        ),
    );
    let trigger = dir.path().join("cutoff");
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let mut cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
        .env("CM_TEST_LEASE_CUTOFF", &trigger)
        .arg(&command)
        .arg("one argument")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let term_path = work.join(".cm/term");
    let ignores_term = work.join(".cm/ignores-term");
    wait_for_worker(&mut cm, &work.join(".cm/harness-pid"));
    let cutoff = trigger_cutoff(&trigger);
    let handled_term = wait_for(10, || {
        std::fs::read_to_string(&term_path).is_ok_and(|text| text.ends_with("handled\n"))
    });
    let alive_in_grace = handled_term && alive(&std::fs::read_to_string(&ignores_term).unwrap());
    let out = cm.wait_with_output().unwrap();
    let finished = now();
    let mut survivors = Vec::new();
    for file in [".cm/harness-pid", ".cm/ignores-term"] {
        let pid = std::fs::read_to_string(work.join(file)).unwrap();
        if ended(&pid) {
            survivors.push(pid);
        }
    }
    assert!(
        survivors.is_empty(),
        "group members survived: {survivors:?}"
    );
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stdout.lines().any(|line| line == usage), "{stdout}");
    assert!(stdout.lines().any(|line| line == grace_usage), "{stdout}");
    assert!(
        stderr.lines().any(|line| line == "before cutoff"),
        "{stderr}"
    );
    assert!(handled_term, "the command did not finish its TERM handler");
    assert!(
        alive_in_grace,
        "the TERM-ignoring descendant was killed during grace"
    );
    let term = std::fs::read_to_string(term_path).unwrap();
    let (when, handled) = term.split_once('\n').unwrap();
    assert_eq!(handled, "handled\n");
    let when: u64 = when.parse().unwrap();
    assert!(
        (cutoff..=cutoff + 2).contains(&when),
        "TERM at {when}, cutoff {cutoff}"
    );
    assert!(
        (cutoff + 5..=cutoff + 8).contains(&finished),
        "finished at {finished}, cutoff {cutoff}"
    );
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/release"));
    let body = sent[0].json();
    assert_eq!(
        body["usage"],
        json!({"input_tokens": 21, "cached_input_tokens": 8, "output_tokens": 4})
    );
    let [record]: [Value; 1] = records(&tokens).try_into().unwrap();
    assert_eq!(
        record["usage"],
        json!({"input_tokens":21,"cached_input_tokens":8,"cache_write_input_tokens":0,"output_tokens":4})
    );
    assert_eq!(record["session_id"], "early");
    assert_eq!(
        record["record"],
        serde_json::from_str::<Value>(usage).unwrap()
    );
    let reason = body["reason"].as_str().unwrap();
    assert!(reason.starts_with("the claim's lease had ten minutes left, so cm killed the worker's command, and the worker left no result"), "{reason}");
    assert!(
        reason.ends_with(&format!(
            "Command {command:?} (cutoff at Unix timestamp {})",
            FAR - 600
        )),
        "{reason}"
    );
}

#[cfg(debug_assertions)]
#[test]
fn a_summary_written_during_the_grace_is_submitted() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let bin = forge(dir.path(), OPENS_ONE);
    let script = r#"
finish() {
    echo done > src.txt
    printf '{"summary":"Finish on TERM"}' > .cm/result.json
    exit 0
}
# Keep wait blocked until the shell itself handles TERM.
trap '' TERM
sleep 30 &
trap finish TERM
: > "$CM_TEST_LEASE_CUTOFF"
wait
"#;
    let trigger = dir.path().join("cutoff");
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let out = run(
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[],
        script,
        &[
            ("CM_TEST_LEASE_CUTOFF", trigger.to_str().unwrap()),
            ("CM_TEST_GRACE_MS", HANDLED),
        ],
        Some(&bin),
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/result"), "{}", sent[0].json());
    let body = sent[0].json();
    assert_eq!(body["kind"], "submission");
    let head = body["revision"]["head"].as_str().unwrap();
    assert_eq!(
        sh(&work, &["log", "-1", "--format=%B", head]),
        "Finish on TERM"
    );
}

#[test]
#[cfg(debug_assertions)]
fn cancellation_during_lease_grace_preserves_reap_paths_and_skips_reporting() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
    let status = dir.path().join("launch-1.setup.json");
    let script = r#"
finish() {
    : > "$CANCEL"
    printf '{"ask":"Finished during grace"}' > .cm/result.json
    exit 0
}
mkdir -p target/debug
trap '' TERM
sleep 30 &
trap finish TERM
: > "$CM_TEST_LEASE_CUTOFF"
wait
"#;
    let out = cm_work(
        &[],
        (&api.url, &tokens),
        &work,
        "lane-a",
        &[
            "--reap",
            "target",
            "--setup-status",
            status.to_str().unwrap(),
        ],
    )
    .env("CM_RUN_WORKER_LAUNCH", "launch-1")
    .env("CANCEL", status.with_extension("cancelled"))
    .env("CM_TEST_LEASE_CUTOFF", dir.path().join("cutoff"))
    .env("CM_TEST_GRACE_MS", HANDLED)
    .args(["sh", "-c", script])
    .output()
    .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(work.join(".cm/result.json").exists());
    assert!(work.join("target/debug").is_dir());
    assert!(results(&api).is_empty());
    assert_eq!(
        api.requests()
            .iter()
            .filter(|r| r.path.ends_with("/runs"))
            .count(),
        1
    );
}

#[cfg(debug_assertions)]
#[test]
fn cutoff_reaps_a_group_still_forking_during_grace() {
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| {
                let dir = tempfile::tempdir().unwrap();
                let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
                let script = format!(
                    r#"{FORKERS}
trap '' TERM
fork_workers
echo $$ > .cm/harness-pid
sleep 30
"#
                );
                let trigger = dir.path().join("cutoff");
                let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
                let mut cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
                    .env("CM_TEST_LEASE_CUTOFF", &trigger)
                    // Each forked sleep lives a second, so the group is at its full size.
                    .env("CM_TEST_GRACE_MS", "1000")
                    .args(["sh", "-c", &script])
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let group = running_group(&mut cm, &work);
                let cutoff = trigger_cutoff(&trigger);
                let out = cm.wait_with_output().unwrap();
                assert!(out.status.success(), "{:?}", text(&out));
                assert_group_ended(&group);
                assert!(now() <= cutoff + 8);
                assert!(results(&api)[0].path.ends_with("/release"));
            });
        }
    });
}

#[cfg(debug_assertions)]
#[test]
fn cutoff_release_keeps_worker_arguments_private_even_when_unsent() {
    const VALUE: &str = "private-fixture-argument";
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let api = api(reply("work", "claim-1", &base, FAR), |req, _| {
        req.path.ends_with("/release").then(|| (503, String::new()))
    });
    let out = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
        .env("CM_TEST_LEASE_CUTOFF", dir.path().join("cutoff"))
        .env("CM_TEST_GRACE_MS", "200")
        .env("CM_PATIENCE_SECONDS", "0")
        .arg("/usr/bin/env")
        .arg(format!("CM_TEST_VALUE={VALUE}"))
        .args(["sh", "-c", r#": > "$CM_TEST_LEASE_CUTOFF"; exec sleep 30"#])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    let sent = results(&api);
    assert!(!sent.is_empty());
    for release in sent {
        assert!(release.path.ends_with("/release"));
        let body = release.json();
        let reason = body["reason"].as_str().unwrap();
        assert!(!reason.contains(VALUE));
        assert!(
            reason.ends_with(&format!(
                "Command \"/usr/bin/env\" (cutoff at Unix timestamp {})",
                FAR - 600
            )),
            "{reason}"
        );
    }
    assert!(!out.status.success());
    assert!(last_line(&out).starts_with("unsent: "), "{stderr}");
    assert!(!stdout.contains(VALUE) && !stderr.contains(VALUE));
    let unsent = std::fs::read_to_string(work.join(".cm/unsent.json")).unwrap();
    assert!(!unsent.contains(VALUE), "{unsent}");
}

#[test]
fn a_persons_harness_finishes_without_a_lease() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "person", FILES);
    let mut claim = reply("work", "claim-1", &base, FAR);
    claim.as_object_mut().unwrap().remove("lease_until");
    let api = api(claim, |_, _| None);
    let out = run(
        (&api.url, &tokens),
        &work,
        "person",
        &[],
        r#"cat; sleep 0.2; echo finished >&2; printf '{"ask":"finished"}' > .cm/result.json"#,
        &[],
        None,
    );
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(
        stdout.lines().any(|line| line == "Do the work."),
        "{stdout}"
    );
    assert!(stderr.lines().any(|line| line == "finished"), "{stderr}");
    let sent = results(&api);
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/asks"));
    assert_eq!(sent[0].json()["reason"], "finished");
}
