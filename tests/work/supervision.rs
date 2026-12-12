use super::*;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;

// Keep the group forking when it is swept. Each forker has a bounded number of
// live children, and those children leave cm's output pipes free to drain.
const FORKERS: &str = r#"
fork_workers() {
    for i in 1 2 3; do
        (while :; do sleep 12 & sleep 0.05; done) </dev/null >/dev/null 2>&1 &
    done
}
"#;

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
wait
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
        let pid = work.join(".cm/harness-pid");
        let running = wait_for(15, || {
            std::fs::metadata(&pid).is_ok_and(|file| file.len() > 0)
        });
        let group = running.then(|| group_of(&std::fs::read_to_string(pid).unwrap()));
        let forking = group
            .as_ref()
            .is_some_and(|id| wait_for(3, || live_group(id).len() >= 6));
        std::thread::sleep(std::time::Duration::from_millis(2 * trial));
        cm.kill().unwrap();
        assert_eq!(cm.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert_group_ended(&group.unwrap());
        assert!(forking, "the harness never forked grandchildren");
        assert!(results(&api).is_empty());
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
wait
"#
    );
    for _ in 0..8 {
        let pid = work.join(".cm/harness-pid");
        let mut cm = Command::new(&binary)
            .args(template.get_args())
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", &tokens)
            .args(["sh", "-c", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let group = running_group(&pid);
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

fn running_group(pid: &Path) -> String {
    assert!(wait_for(10, || {
        std::fs::metadata(pid).is_ok_and(|file| file.len() > 0)
    }));
    group_of(&std::fs::read_to_string(pid).unwrap())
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
fn watcher_death_still_cleans_up_at_exit_and_cutoff() {
    std::thread::scope(|scope| {
        for cut in [false, true] {
            scope.spawn(move || {
                let dir = tempfile::tempdir().unwrap();
                let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
                let script = r#"
trap '' TERM
sleep 30 </dev/null >/dev/null 2>&1 &
echo $$ > .cm/harness-pid
while [ ! -e .cm/exit ]; do sleep 0.03; done
"#;
                let cutoff = now() + 6;
                let lease = if cut { cutoff + 600 } else { FAR };
                let api = api(reply("work", "claim-1", &base, lease), |_, _| None);
                let mut cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
                    .args(["sh", "-c", script])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let group = running_group(&work.join(".cm/harness-pid"));
                let watcher = watcher_of(cm.id(), &group);
                let killed = Command::new("kill")
                    .args(["-KILL", &watcher])
                    .status()
                    .unwrap();
                assert!(killed.success());
                if !cut {
                    std::fs::write(work.join(".cm/exit"), []).unwrap();
                }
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
                if cut {
                    assert!(now() <= cutoff + 8);
                }
            });
        }
    });
}

#[test]
fn cutoff_lets_the_harness_handle_term_then_kills_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let command = dir.path().join("cutoff-worker");
    let usage = r#"{"usage":{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4}}"#;
    let grace_usage = r#"{"usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}}"#;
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
echo $$ > .cm/harness-pid
printf '%s\n' '{usage}'
echo 'before cutoff' >&2
sleep 30 & wait
"#
        ),
    );
    let cutoff = now() + 6;
    let api = api(reply("work", "claim-1", &base, cutoff + 600), |_, _| None);
    let cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
        .arg(&command)
        .arg("one argument")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let term_path = work.join(".cm/term");
    let ignores_term = work.join(".cm/ignores-term");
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
    let reason = body["reason"].as_str().unwrap();
    assert!(reason.starts_with("the claim's lease had ten minutes left, so cm killed the worker's command, and the worker left no result"), "{reason}");
    assert!(
        reason.ends_with(&format!(
            "Command {command:?} (cutoff at Unix timestamp {cutoff})"
        )),
        "{reason}"
    );
}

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
wait
"#
                );
                let cutoff = now() + 5;
                let api = api(reply("work", "claim-1", &base, cutoff + 600), |_, _| None);
                let cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
                    .args(["sh", "-c", &script])
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let pid = work.join(".cm/harness-pid");
                let running = wait_for(4, || {
                    std::fs::metadata(&pid).is_ok_and(|file| file.len() > 0)
                });
                let group = running.then(|| group_of(&std::fs::read_to_string(pid).unwrap()));
                let out = cm.wait_with_output().unwrap();
                assert_group_ended(&group.unwrap());
                assert!(out.status.success(), "{:?}", text(&out));
                assert!(now() <= cutoff + 8);
                assert!(results(&api)[0].path.ends_with("/release"));
            });
        }
    });
}

#[test]
fn cutoff_release_keeps_worker_arguments_private_even_when_unsent() {
    const VALUE: &str = "private-fixture-argument";
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let cutoff = now() + 5;
    let api = api(reply("work", "claim-1", &base, cutoff + 600), |req, _| {
        req.path.ends_with("/release").then(|| (503, String::new()))
    });
    let out = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
        .env("CM_PATIENCE_SECONDS", "0")
        .arg("/usr/bin/env")
        .arg(format!("CM_TEST_VALUE={VALUE}"))
        .args(["sleep", "30"])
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
                "Command \"/usr/bin/env\" (cutoff at Unix timestamp {cutoff})"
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
