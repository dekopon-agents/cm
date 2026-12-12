use super::*;
use std::os::unix::process::ExitStatusExt;
use std::process::Stdio;

#[test]
fn sigkill_repeatedly_removes_the_running_harness_and_grandchild() {
    let script = r#"
sleep 30 &
printf '%s\n%s\n' "$$" "$!" > .cm/pids.part
mv .cm/pids.part .cm/pids
wait
"#;
    for _ in 0..8 {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
        let api = api(reply("work", "claim-1", &base, FAR), |_, _| None);
        let mut cm = cm_work(&[], (&api.url, &tokens), &work, "lane-a", &[])
            .args(["sh", "-c", script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pids = work.join(".cm/pids");
        let running = wait_for(15, || pids.exists());
        cm.kill().unwrap();
        assert_eq!(cm.wait().unwrap().signal(), Some(libc::SIGKILL));
        assert!(running, "the harness never recorded its process group");
        let pids = std::fs::read_to_string(pids).unwrap();
        let survivors: Vec<_> = pids.lines().filter(|pid| ended(pid)).collect();
        assert!(
            survivors.is_empty(),
            "group members survived: {survivors:?}"
        );
        assert!(results(&api).is_empty());
    }
}

#[test]
fn cutoff_lets_the_harness_handle_term_then_kills_its_group() {
    let dir = tempfile::tempdir().unwrap();
    let (work, tokens, base) = scene(dir.path(), "lane-a", FILES);
    let command = dir.path().join("cutoff-worker");
    let usage = r#"{"usage":{"input_tokens":21,"cached_input_tokens":8,"output_tokens":4}}"#;
    executable(
        &command,
        &format!(
            r#"#!/bin/sh
trap 'date +%s > .cm/term; echo handled >> .cm/term; exit 0' TERM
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
            "Command [{command:?}, \"one argument\"] (cutoff at Unix timestamp {cutoff})"
        )),
        "{reason}"
    );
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
