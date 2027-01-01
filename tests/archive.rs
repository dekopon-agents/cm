//! Archiving finished cards and reading them back, against the stand-in.
#![allow(clippy::disallowed_methods)]

mod common;

use common::*;
use serde_json::{Value, json};
use std::process::Output;

fn run(api: &StandIn, scope: &str, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "rain", scope, None);
    cm(&api.url, dir.path(), &[&["--epoch", "rain"], args].concat())
}

fn success(out: Output) -> String {
    assert!(out.status.success(), "{:?}", text(&out));
    text(&out).0
}

const SWEEP: &[&str] = &["card", "archive", "--ended-before", "7d", "--reason", "old"];

#[test]
fn named_changes_send_one_plan_request_and_print_only_changed_cards() {
    for verb in ["archive", "unarchive"] {
        let api = StandIn::start(|_, _| (200, r#"{"cards":["two","one"]}"#));
        let out = run(
            &api,
            "plan",
            &["card", verb, "one", "two", "three", "--reason", "all done"],
        );
        assert_eq!(success(out), format!("two\none\n2 {verb}d\n"));
        let calls = api.requests();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "POST");
        assert_eq!(calls[0].path, format!("/v1/epochs/rain/{verb}"));
        assert_eq!(
            calls[0].json(),
            json!({"cards":["one","two","three"],"reason":"all done"})
        );
    }
}

fn names(n: usize) -> Vec<String> {
    (1..=n).map(|i| format!("old-{i}")).collect()
}

#[test]
fn both_commands_accept_500_names_and_send_nothing_for_501() {
    let names = names(501);
    for verb in ["archive", "unarchive"] {
        let api = StandIn::start(|_, _| (200, r#"{"cards":[]}"#));
        let mut args = vec!["card", verb, "--reason", "old"];
        args.extend(names.iter().map(String::as_str));
        let out = run(&api, "plan", &args);
        assert!(!out.status.success());
        assert!(text(&out).1.contains("at most 500"), "{:?}", text(&out));
        assert!(api.requests().is_empty());
        args.pop();
        assert_eq!(success(run(&api, "plan", &args)), format!("0 {verb}d\n"));
        let calls = api.requests();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].json()["cards"], json!(names[..500]));
    }
}

#[test]
fn invalid_selections_and_missing_reasons_fail_in_the_parser() {
    let api = StandIn::start(|_, _| (500, ""));
    for args in [
        &[
            "card",
            "archive",
            "one",
            "--ended-before",
            "7d",
            "--reason",
            "old",
        ][..],
        &["card", "archive", "--reason", "old"],
        &["card", "archive", "--ended-before", "7", "--reason", "old"],
        &["card", "archive", "one"],
        &["card", "unarchive", "--reason", "old"],
        &["card", "unarchive", "one"],
        &["board", "--all"],
    ] {
        let out = run(&api, "plan", args);
        assert_eq!(out.status.code(), Some(2), "{args:?} {:?}", text(&out));
        assert!(text(&out).1.starts_with("error:"), "{:?}", text(&out));
    }
    assert!(api.requests().is_empty());
}

#[test]
fn an_age_outside_the_past_and_blank_reasons_send_nothing() {
    let api = StandIn::start(|_, _| (500, ""));
    for (args, why) in [
        (
            &["card", "archive", "--ended-before=-1d", "--reason", "old"][..],
            "nonnegative age",
        ),
        (
            &[
                "card",
                "archive",
                "--ended-before",
                "999999d",
                "--reason",
                "old",
            ],
            "before 1970",
        ),
        (&["card", "archive", "one", "--reason", " "], "Add --reason"),
        (
            &["card", "unarchive", "one", "--reason", "a\nb"],
            "on one line",
        ),
    ] {
        let out = run(&api, "plan", args);
        assert!(!out.status.success());
        assert!(text(&out).1.contains(why), "{:?}", text(&out));
    }
    assert!(api.requests().is_empty());
}

#[test]
fn archive_help_explains_eligibility_undo_and_files() {
    let api = StandIn::start(|_, _| (500, ""));
    let help = success(run(&api, "plan", &["card", "archive", "--help"]));
    for part in [
        "shipped or cancelled work cards and lane bugs",
        "moves no file",
        "cm card unarchive",
        "500",
        "cm card archive --ended-before 7d --reason",
    ] {
        assert!(help.contains(part), "{help}");
    }
}

#[test]
fn archive_refusals_keep_the_api_sentence_and_stop() {
    for (code, words) in [
        ("archive_live", "one and two are still live"),
        ("archive_subject", "name one instead of one~gate~1"),
    ] {
        let api = StandIn::start(move |_, _| (409, problem(code, words)));
        let card = if code == "archive_subject" {
            "one~gate~1"
        } else {
            "one"
        };
        let out = run(
            &api,
            "plan",
            &["card", "archive", card, "two", "--reason", "old"],
        );
        assert!(!out.status.success());
        let (stdout, stderr) = text(&out);
        assert_eq!(stdout, "");
        assert!(stderr.contains(&format!("{code}: {words}")), "{stderr}");
        assert_eq!(api.requests().len(), 1);
    }
}

#[test]
fn a_sweep_of_501_uses_one_cutoff_and_stops_after_two_calls() {
    let api = StandIn::start(|_, n| {
        if n == 0 {
            // Cross a second boundary so recomputing the cutoff would change it.
            std::thread::sleep(std::time::Duration::from_secs(1));
            (200, json!({"cards":names(500),"left":1}).to_string())
        } else {
            (200, json!({"cards":["old-501"],"left":0}).to_string())
        }
    });
    let week_ago = || std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() - 7 * 86400;
    let before = week_ago();
    let out = success(run(&api, "plan", SWEEP));
    assert_eq!(out, format!("{}\n501 archived\n", names(501).join("\n")));
    let calls = api.requests();
    assert_eq!(calls.len(), 2);
    let cutoff = calls[0].json()["ended_before"].as_u64().unwrap();
    assert!((before..=week_ago()).contains(&cutoff));
    for call in calls {
        assert_eq!(call.path, "/v1/epochs/rain/archive");
        assert_eq!(call.json(), json!({"ended_before":cutoff,"reason":"old"}));
    }
}

#[test]
fn json_collects_changes_across_batches_until_left_is_zero() {
    let api = StandIn::start(|_, n| match n {
        0 => (200, r#"{"cards":["one"],"left":2}"#),
        _ => (200, r#"{"cards":["two","three"],"left":0}"#),
    });
    let out = success(run(&api, "plan", &[SWEEP, &["--json"]].concat()));
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap(),
        json!({"cards":["one","two","three"],"count":3})
    );
    assert_eq!(api.requests().len(), 2);
}

#[test]
fn a_failed_batch_counts_confirmed_changes_and_a_rerun_finishes() {
    for disconnect in [false, true] {
        let api = StandIn::start_with(move |_, n| match n {
            0 => Reply::Answer(200, json!({"cards":names(500),"left":1}).to_string()),
            1 if disconnect => Reply::Disconnect,
            1 => Reply::Answer(409, problem("archive_live", "last is live")),
            // The lost reply was for a committed batch. A refused batch is still eligible.
            _ if disconnect => Reply::Answer(200, json!({"cards":[],"left":0}).to_string()),
            _ => Reply::Answer(200, json!({"cards":["last"],"left":0}).to_string()),
        });
        let out = run(&api, "plan", SWEEP);
        assert!(!out.status.success());
        let (stdout, stderr) = text(&out);
        assert_eq!(stdout, format!("{}\n", names(500).join("\n")));
        assert!(stderr.contains("500 confirmed archived"), "{stderr}");
        if !disconnect {
            assert!(stderr.contains("last is live"), "{stderr}");
        }
        assert_eq!(api.requests().len(), 2);
        let again = success(run(&api, "plan", SWEEP));
        assert_eq!(
            again,
            if disconnect {
                "0 archived\n"
            } else {
                "last\n1 archived\n"
            }
        );
        assert_eq!(api.requests().len(), 3);
    }
}

fn board() -> Value {
    let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
    board["cards"] =
        json!([{"card":"live","lane":"blue","state":"planned","waits_on":[],"stale":[]}]);
    board["lanes"] = json!([{"lane":"blue","paused":true,"setup_releases":2}]);
    board
}

const LIVE: &str = "live blue planned\n1 cards, 1 lanes (1 paused: blue), 0 forces, 0 preflight rejections\nblue: 2 setup releases\n";

#[test]
fn the_default_board_keeps_its_text_json_and_only_read() {
    let api = StandIn::start(|_, _| (200, board().to_string()));
    assert_eq!(success(run(&api, "read", &["board"])), LIVE);
    assert_eq!(
        success(run(&api, "read", &["board", "--json"])),
        format!("{}\n", board())
    );
    let calls = api.requests();
    assert_eq!(calls.len(), 2);
    assert!(
        calls
            .iter()
            .all(|r| r.path == "/v1/epochs/rain/board?setup=true")
    );
}

fn endings() -> Vec<Value> {
    vec![
        json!({"card":"three","lane":"blue","state":"shipped","archived_at":600,"ended_at":300,"title":"Third"}),
        json!({"card":"two","lane":"red","state":"cancelled","archived_at":700,"ended_at":120}),
        json!({"card":"one","lane":"blue","state":"shipped","title":"First"}),
    ]
}

#[test]
fn board_shows_kind_only_on_the_live_and_finished_cards_that_have_one() {
    let api = StandIn::start(|req, _| {
        if board_read(req) {
            let mut board = board();
            let mut typed = board["cards"][0].clone();
            typed["card"] = json!("typed");
            typed["promise"] = json!("eval");
            board["cards"].as_array_mut().unwrap().push(typed);
            return (200, board.to_string());
        }
        let mut cards = endings();
        cards[2]["promise"] = json!("design");
        (200, json!({"cards":cards,"left_out":0}).to_string())
    });
    let text = success(run(&api, "read", &["board", "--archived"]));
    assert!(
        text.starts_with("live blue planned\ntyped blue planned kind=eval\n"),
        "{text}"
    );
    assert!(
        text.ends_with("one blue shipped - kind=design First\n"),
        "{text}"
    );
}

#[test]
fn archived_board_appends_one_or_three_pages_in_api_order() {
    let first = "Finished cards:\nthree blue archived (shipped) 1970-01-01 00:05 UTC Third\n";
    for all in [false, true] {
        let api = StandIn::start(|req, _| {
            let index = match req.path.as_str() {
                "/v1/epochs/rain/board?setup=true" => return (200, board().to_string()),
                "/v1/epochs/rain/ended" => 0,
                "/v1/epochs/rain/ended?after=three" => 1,
                "/v1/epochs/rain/ended?after=two" => 2,
                _ => return (404, problem("no_path", "unexpected page")),
            };
            (
                200,
                json!({"cards":[endings()[index]],"left_out":2-index}).to_string(),
            )
        });
        let mut args = vec!["board", "--archived"];
        let (last, count) = if all {
            args.push("--all");
            (
                "two red archived (cancelled) 1970-01-01 00:02 UTC\none blue shipped - First\n",
                3,
            )
        } else {
            ("2 more. Run cm board --archived --all to see them.\n", 1)
        };
        assert_eq!(
            success(run(&api, "read", &args)),
            format!("{LIVE}{first}{last}")
        );
        args.push("--json");
        let value: Value = serde_json::from_str(&success(run(&api, "read", &args))).unwrap();
        assert_eq!(
            value,
            json!({"board":board(),"ended":endings()[..count],"left_out":3-count})
        );
        assert_eq!(api.requests().len(), 2 * (1 + count));
    }
}

#[test]
fn empty_batches_and_pages_with_more_left_stop_instead_of_looping() {
    let api = StandIn::start(|req, n| match (req.path.as_str(), n) {
        ("/v1/epochs/rain/archive", 0) => (200, r#"{"cards":[],"left":1}"#.to_owned()),
        (_, 1) if board_read(req) => (200, board().to_string()),
        ("/v1/epochs/rain/ended", 2) => (200, r#"{"cards":[],"left_out":1}"#.to_owned()),
        _ => (500, String::new()),
    });
    let out = run(&api, "plan", SWEEP);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("no cards changed"));
    let out = run(&api, "read", &["board", "--archived", "--all"]);
    assert!(!out.status.success());
    assert!(text(&out).1.contains("no new name"));
    assert_eq!(api.requests().len(), 3);
}

#[test]
fn events_reads_both_archive_verbs_with_all_names() {
    let api = StandIn::start(|_, _| {
        let entries: Vec<_> = ["archive", "unarchive"]
            .iter()
            .enumerate()
            .map(|(i, verb)| {
                json!({"seq":i+1,"actor":"planner","at":120,"verb":verb,
                "event":{"verb":verb,"reason":"records","cards":["one","two"]}})
            })
            .collect();
        (
            200,
            json!({"lineage":"v1","page":"all","entries":entries}).to_string(),
        )
    });
    assert_eq!(
        success(run(&api, "read", &["events", "--all"])),
        "1 120 planner archive\n2 120 planner unarchive\nlineage v1 (all)\n"
    );
}
