//! Run cm against a stand-in playwright-cli. Node executes the same browser
//! function as Playwright, with a scripted Slack API and no network access.
#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;

use common::{cm_command, executable, text};
use serde_json::Value;

const HEADER: &str = r#"workspace = "T0"
channel = "C0"
bot = "U0"
[who.first]
user = "U1"
folder = "one"
session = "first"
[who.second]
user = "U2"
folder = "two"
session = "second"
"#;

const FIRST: &str = r#"{ who = "first", text = "expected", mention = true }"#;
const LINK: &str = "https://app.slack.com/client/T0/C0/thread/C0-10.000001";

fn case(steps: &str, check: &str, limit: u32) -> String {
    format!(
        "\n[[cases]]\nname = 'sample'\nlimit_seconds = {limit}\nsay = [{steps}]\n[cases.check]\n{check}\n"
    )
}

struct Run {
    out: String,
    err: String,
    calls: Vec<Value>,
    finished_ms: u128,
}

impl Run {
    fn calls(&self, method: &str) -> Vec<&Value> {
        self.calls
            .iter()
            .filter(|c| c["method"] == method)
            .collect()
    }
}

fn play(scenario: &str, cases: &str, exit: i32) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("one")).unwrap();
    fs::create_dir(root.join("two")).unwrap();
    fs::write(root.join("input.csv"), "a,b").unwrap();
    fs::write(root.join("cases.toml"), format!("{HEADER}{cases}")).unwrap();
    executable(
        &root.join("playwright-cli"),
        include_str!("chat_cases/playwright-cli.cjs"),
    );
    let mut command = cm_command();
    if matches!(
        scenario,
        "slow" | "step_timeout" | "expired" | "no_share" | "deleted" | "public"
    ) {
        command
            .env("CM_TEST_CHAT_START_AFTER_POLL", "1")
            .env("CM_TEST_GRACE_MS", "200");
    }
    let output = command
        .env("SCENARIO", scenario)
        .env(
            "PATH",
            format!("{}:{}", root.display(), std::env::var("PATH").unwrap()),
        )
        .arg("chat-cases")
        .arg(root.join("cases.toml"))
        .output()
        .unwrap();
    let finished_ms = std::time::UNIX_EPOCH.elapsed().unwrap().as_millis();
    let (out, err) = text(&output);
    let log = fs::read_to_string(root.join("calls")).unwrap_or_default();
    assert!(!format!("{out}{err}{log}").contains("page-only-sentinel"));
    assert_eq!(output.status.code(), Some(exit), "{out}{err}\n{log}");
    let calls = log
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    Run {
        out,
        err,
        calls,
        finished_ms,
    }
}

#[test]
fn blocks_tables_and_files_on_a_second_page_pass_after_ten_quiet_seconds() {
    let checks = "contains = ['done', 'cell', 'rich text']\nexcludes = ['expected']\nfile_suffix = '.csv'\nmin = 1\nmax = 1";
    let run = play("blocks", &case(FIRST, checks, 20), 0);
    assert_eq!(run.out, "pass sample\n");
    let polls = run.calls("conversations.replies");
    assert_eq!(polls[1]["cursor"], "next");
    assert!(polls.len() >= 12);
    assert!(
        polls.last().unwrap()["time"].as_u64().unwrap() - polls[0]["time"].as_u64().unwrap()
            >= 9900
    );
}

#[test]
fn changing_text_keeps_a_matching_answer_from_settling() {
    let run = play("changing_text", &case(FIRST, "contains = ['done']", 16), 1);
    assert!(
        run.out
            .contains("thread did not stay unchanged for ten seconds"),
        "{}",
        run.out
    );
}

#[test]
fn changing_attachment_action_id_keeps_an_answered_step_waiting() {
    let steps = format!("{FIRST}, {{ who = 'second', text = 'more', when = 'answered' }}");
    let run = play("changing_action", &case(&steps, "", 16), 1);
    assert!(run.out.contains("did not finish an answer"), "{}", run.out);
    assert_eq!(run.calls("chat.postMessage").len(), 1);
}

#[test]
fn a_long_pause_does_not_end_the_case() {
    let run = play("pause", &case(FIRST, "contains = ['done']", 32), 0);
    let polls = run.calls("conversations.replies");
    assert!(polls.len() >= 12);
    assert!(polls[6]["time"].as_u64().unwrap() - polls[0]["time"].as_u64().unwrap() > 10000);
    // The stand-in logs the request before the final read can finish the quiet period.
    let quiet_ms = run.finished_ms - u128::from(polls[6]["time"].as_u64().unwrap());
    assert!(
        quiet_ms >= 9900,
        "only {quiet_ms} ms since the answer changed"
    );
}

fn fails(scenario: &str, check: &str, reason: &str) -> Run {
    let run = play(scenario, &case(FIRST, check, 3), 1);
    assert!(run.out.starts_with("fail sample:"), "{}", run.out);
    assert!(run.out.contains(reason), "{}", run.out);
    assert!(run.out.contains(LINK), "{}", run.out);
    run
}

#[test]
fn no_answer() {
    fails("silent", "", "0 bot messages");
}

#[test]
fn question_text_cannot_pass() {
    fails("ordinary", "contains = ['expected']", "missing text");
}

#[test]
fn too_many_messages() {
    fails("too_many", "max = 1", "2 bot messages, expected at most 1");
}

#[test]
fn missing_bot_file() {
    fails("ordinary", "file_suffix = '.csv'", "missing file");
}

#[test]
fn forbidden_text() {
    fails("ordinary", "excludes = ['done']", "forbidden text");
}

#[test]
fn deletion_and_repost_is_still_a_deletion() {
    fails("deleted", "no_deletions = true", "disappeared");
}

#[test]
fn second_speaker_posts_as_soon_as_the_answer_begins() {
    let steps = format!("{FIRST}, {{ who = 'second', text = 'stop', when = 'begun' }}");
    let run = play("speakers", &case(&steps, "contains = ['done']", 20), 0);
    let posts = run.calls("chat.postMessage");
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0]["text"], "<@U0> expected");
    assert_eq!(posts[0]["channel"], "C0");
    assert!(posts[0]["thread_ts"].is_null());
    assert_eq!(posts[1]["session"], "-s=second");
    assert_eq!(posts[1]["thread_ts"], "10.000001");
    assert_eq!(posts[1]["text"], "stop");
    let polls = run.calls("conversations.replies");
    assert_eq!(polls[0]["session"], "-s=first");
    assert_eq!(polls[1]["session"], "-s=second");
}

#[test]
fn answered_waits_for_quiet_and_does_not_reuse_the_first_answer() {
    let steps = format!(
        "{FIRST}, {{ who = 'second', text = 'more', when = 'answered' }}, {{ who = 'first', text = 'stop', when = 'begun' }}"
    );
    let run = play("ordinary", &case(&steps, "", 17), 1);
    assert!(run.out.contains("did not begin"), "{}", run.out);
    let posts = run.calls("chat.postMessage");
    assert_eq!(posts.len(), 2);
    assert!(posts[1]["time"].as_u64().unwrap() - posts[0]["time"].as_u64().unwrap() >= 10000);
}

#[test]
fn identity_and_session_refusals_never_send() {
    for scenario in ["workspace", "user", "offline", "changed", "send_429"] {
        let run = play(
            scenario,
            &case(if scenario == "changed" { FILE } else { FIRST }, "", 5),
            2,
        );
        assert!(run.calls("chat.postMessage").is_empty());
        assert!(run.calls("files.getUploadURLExternal").is_empty());
        assert!(format!("{}{}", run.out, run.err).contains("session"));
    }
}

#[test]
fn unconfirmed_sends_are_never_repeated() {
    let first = play("lost", &case(FIRST, "", 5), 1);
    assert!(
        first
            .out
            .contains("first send unconfirmed, thread link unavailable")
    );
    assert_eq!(first.calls("chat.postMessage").len(), 1);
    let later = play("later", &case(&format!("{FIRST}, {FIRST}"), "", 5), 1);
    assert!(later.out.contains(LINK) && later.out.contains("send unconfirmed"));
    assert_eq!(later.calls("chat.postMessage").len(), 2);
    assert!(later.calls("conversations.replies").is_empty());
}

const FILE: &str = "{ who = 'first', text = 'read', file = 'input.csv' }";

#[test]
fn file_root_and_reply_are_each_shared_once() {
    let steps = format!("{FILE}, {{who = 'second', text = 'again', file = 'input.csv'}}");
    let run = play("files", &case(&steps, "", 20), 0);
    assert!(run.calls("chat.postMessage").is_empty());
    let slots = run.calls("files.getUploadURLExternal");
    assert_eq!(slots.len(), 2);
    for slot in slots {
        assert_eq!(slot["filename"], "input.csv");
        assert_eq!(slot["length"], "3");
    }
    let uploads = run.calls("upload");
    assert_eq!(uploads.len(), 2);
    assert!(uploads.iter().all(|u| u["data"] == "a,b"));
    let sends = run.calls("files.completeUploadExternal");
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0]["initial_comment"], "read");
    assert_eq!(sends[0]["channel_id"], "C0");
    assert!(sends[0]["thread_ts"].is_null());
    assert_eq!(sends[1]["initial_comment"], "again");
    assert_eq!(sends[1]["thread_ts"], "10.000001");
    for (send, id) in sends.iter().zip(["F1", "F2"]) {
        let files: Value = serde_json::from_str(send["files"].as_str().unwrap()).unwrap();
        assert_eq!(files[0]["id"], id);
    }
    let info = run.calls("files.info");
    assert_eq!(info.len(), 2);
    assert!(info.iter().all(|c| c["file"] == "F1"));
    assert!(
        run.calls("conversations.replies")
            .iter()
            .all(|c| c["ts"] == "10.000001")
    );
}

#[test]
fn lost_completion_and_missing_share_do_not_repeat_the_upload() {
    for scenario in ["lost_file", "no_share"] {
        let run = play(scenario, &case(FILE, "", 3), 1);
        assert!(run.out.contains("thread link unavailable"));
        assert_eq!(run.calls("files.completeUploadExternal").len(), 1);
        if scenario == "lost_file" {
            assert!(run.out.contains("first send unconfirmed"));
        } else {
            assert_eq!(run.calls("files.info").len(), 2);
        }
    }
}

#[test]
fn each_case_starts_afresh_after_a_failure() {
    let first = case(FIRST, "min = 2", 3);
    let second = case(FIRST, "", 20).replace("sample", "next");
    let run = play("ordinary", &(first + &second), 1);
    assert_eq!(run.out.lines().count(), 2);
    assert!(run.out.starts_with("fail sample") && run.out.ends_with("pass next\n"));
    let posts = run.calls("chat.postMessage");
    assert_eq!(posts.len(), 2);
    assert!(posts.iter().all(|p| p["thread_ts"].is_null()));
    assert_eq!(
        run.calls("conversations.replies").last().unwrap()["ts"],
        "12.000001"
    );
}

#[test]
fn whole_example_and_line_numbered_errors_before_any_browser_call() {
    let help = cm_command()
        .args(["chat-cases", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help = text(&help).0;
    let example = help.split_once("Example cases.toml\n\n").unwrap().1;
    let table: toml::Table = toml::from_str(example).unwrap();
    assert_eq!(table["cases"][0]["say"].as_array().unwrap().len(), 2);
    let first = case(FIRST, "", 5);
    for (bad, expected) in [
        ("say = [", "line "),
        (
            "say = [{who='first', text='test', when='begun'}]\n[cases.check]",
            "first step",
        ),
        (
            "say = [{who='first', text='test'}]\n[cases.check]\ncontains=['word']\nexcludes=['word']",
            "both required",
        ),
        (
            "say = [{who='missing', text='test'}]\n[cases.check]\nmin=3\nmax=1",
            "unknown speaker",
        ),
        (
            "say = [{who='first', text='test', file='absent'}]\n[cases.check]",
            "absent",
        ),
        (
            "say = [{who='first', text='test', when='later'}]\n[cases.check]",
            "line ",
        ),
        (
            "say = [{who='first', text='test', typo=true}]\n[cases.check]",
            "line ",
        ),
    ] {
        let prefix = format!("{first}\n[[cases]]\nname = 'bad'\nlimit_seconds = 5\n");
        let run = play("ordinary", &format!("{prefix}{bad}"), 2);
        assert!(run.calls.is_empty());
        assert!(run.err.contains(expected), "{}", run.err);
        assert!(
            run.err.contains(&format!(
                "line {}",
                HEADER.lines().count()
                    + prefix.lines().count()
                    + if expected == "both required" { 3 } else { 1 }
            )),
            "{}",
            run.err
        );
        if expected == "unknown speaker" {
            assert!(run.err.contains("max is below min"));
        }
    }
}

#[test]
fn timeout_and_unreadable_confirmation_are_final_and_private() {
    for scenario in ["bad_output", "hang"] {
        let run = play(scenario, &case(FIRST, "", 2), 1);
        assert!(
            run.out
                .contains("first send unconfirmed, thread link unavailable")
        );
        assert_eq!(run.calls("chat.postMessage").len(), 1);
    }
}

#[test]
fn api_refusals_do_not_echo_the_response_or_repeat_the_post() {
    let rejected = play("rejected", &case(FIRST, "", 3), 1);
    assert!(rejected.out.contains("Slack rejected the send"));
    assert_eq!(rejected.calls("chat.postMessage").len(), 1);
    fails("read_error", "", "conversations.replies failed");
}

#[test]
fn public_file_share_identifies_the_step_even_without_files_in_replies() {
    let steps = format!("{FILE}, {{who='second', text='more', when='begun'}}");
    let run = play("public", &case(&steps, "contains=['done']", 3), 1);
    assert_eq!(run.calls("chat.postMessage").len(), 1);
    assert!(run.out.contains(LINK) && run.out.contains("missing text"));
}

#[test]
fn attachment_cells_count_and_edits_restart_the_quiet_period() {
    let check = "contains=['attached', '1', '2']\nexcludes=['12']";
    let run = play("attachments", &case(FIRST, check, 20), 0);
    let polls = run.calls("conversations.replies");
    assert!(
        polls.last().unwrap()["time"].as_u64().unwrap() - polls[1]["time"].as_u64().unwrap()
            >= 9900
    );
}

#[test]
fn attachment_cells_can_be_forbidden() {
    fails("attachments", "excludes=['attached']", "forbidden text");
}

#[test]
fn ambiguous_slack_faults_never_repeat_a_send() {
    for fault in ["internal_error", "fatal_error"] {
        for (step, method) in [
            (FIRST.replace("expected", "fault"), "chat.postMessage"),
            (
                FILE.replace("read", "fault"),
                "files.completeUploadExternal",
            ),
        ] {
            let first = play(fault, &case(&step, "", 5), 1);
            assert!(
                first
                    .out
                    .starts_with("fail sample: first send unconfirmed, thread link unavailable"),
                "{}",
                first.out
            );
            assert_eq!(first.calls(method).len(), 1);
            assert!(first.calls("files.info").is_empty());
            let later = play(fault, &case(&format!("{FIRST}, {step}"), "", 5), 1);
            assert!(
                later.out.contains("send unconfirmed") && later.out.contains(LINK),
                "{}",
                later.out
            );
            assert_eq!(
                later.calls(method).len(),
                if method == "chat.postMessage" { 2 } else { 1 }
            );
            assert!(later.calls("conversations.replies").is_empty());
        }
    }
}

fn check_read_auth_rate_limit(step: &str, expected_link: &str) {
    let first = case(step, "", 5);
    let next = case(FIRST, "", 20).replace("sample", "next");
    let run = play("read_429", &(first + &next), 1);
    assert!(run.out.starts_with("fail sample:"), "{}", run.out);
    assert!(
        run.out.contains("auth.test") && run.out.contains("429"),
        "{}",
        run.out
    );
    assert!(run.out.contains(expected_link), "{}", run.out);
    assert!(run.out.ends_with("pass next\n"));
    assert_eq!(
        run.calls("chat.postMessage").len() + run.calls("files.completeUploadExternal").len(),
        2
    );
}

#[test]
fn read_auth_rate_limit_after_text_fails_only_the_current_case() {
    check_read_auth_rate_limit(FIRST, LINK);
}

#[test]
fn read_auth_rate_limit_after_file_fails_only_the_current_case() {
    check_read_auth_rate_limit(FILE, "thread link unavailable");
}

#[test]
fn a_deadline_inside_a_poll_preserves_the_last_judgment() {
    let run = fails("slow", "", "0 bot messages, expected at least 1");
    assert_eq!(run.calls("chat.postMessage").len(), 1);
    assert_eq!(run.calls("conversations.replies").len(), 2);
}

#[test]
fn a_deadline_inside_a_step_wait_keeps_the_reason() {
    for (scenario, when, reason) in [
        ("step_timeout", "begun", "did not begin"),
        ("expired", "answered", "did not finish"),
    ] {
        let steps = format!("{FIRST}, {{who='second', text='stop', when='{when}'}}");
        let run = play(scenario, &case(&steps, "", 3), 1);
        assert!(
            run.out.contains(reason) && run.out.contains(LINK),
            "{}",
            run.out
        );
        assert_eq!(run.calls("chat.postMessage").len(), 1);
        assert_eq!(run.calls("conversations.replies").len(), 2);
    }
}

#[test]
fn zero_messages_conflicts_with_required_text_and_files_before_sending() {
    for required in ["contains=['word']", "file_suffix='.csv'"] {
        let cases = case(FIRST, &format!("min=0\nmax=0\n{required}"), 2);
        let run = play("ordinary", &cases, 2);
        let line = HEADER.lines().count() + cases.lines().position(|l| l == "max=0").unwrap() + 1;
        assert!(
            run.err.contains(&format!("line {line}: max")),
            "{}",
            run.err
        );
        assert!(run.calls.is_empty());
    }
}
