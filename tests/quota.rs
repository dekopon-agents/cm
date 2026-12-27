//! `cm quota` against the stand-in: what registering an account sends, how the accounts are
//! listed, and what a reload of a login prints.

#![allow(clippy::disallowed_methods)]

mod common;

use std::process::Output;

use common::*;
use serde_json::{Value, json};

/// 2026-01-02 03:04 UTC.
const RESET: u64 = 1_767_323_040;

fn now() -> u64 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()
}

/// Runs `cm quota` with a token for `scope` alone, so a command that needs another fails.
fn quota(api: &StandIn, scope: &str, args: &[&str]) -> Output {
    let tokens = tempfile::tempdir().unwrap();
    token(tokens.path(), "demo", scope, None);
    let args = [&["--epoch", "demo", "quota"], args].concat();
    cm(&api.url, tokens.path(), &args)
}

fn account(name: &str, credential: Value, reading: Option<Value>) -> Value {
    let mut account = json!({"account": name, "provider": "anthropic-subscription",
        "place": 1, "logins": [],
        "reserves": {"five_hour": 0.0, "weekly": 12.5}, "credential": credential,
        "made": 1_000, "made_by": "admin", "changed": 2_000, "changed_by": "admin",
        "reason": "a new subscription"});
    if let Some(reading) = reading {
        account["reading"] = reading;
    }
    account
}

const ADD: &[&str] = &[
    "account",
    "add",
    "claude:demo",
    "--provider",
    "anthropic-subscription",
    "--reason",
    "keep some back",
];

#[test]
fn add_sends_only_the_reserves_it_was_given() {
    for (reserves, wanted) in [
        (&[][..], None),
        (&["weekly=12.5"], Some(json!({"weekly": 12.5}))),
        (&["five-hour=0"], Some(json!({"five_hour": 0.0}))),
        (
            &["weekly=100", "five-hour=5"],
            Some(json!({"five_hour": 5.0, "weekly": 100.0})),
        ),
    ] {
        let state = json!({"state": "vault_unreachable", "cause": "pending"});
        let api = StandIn::start(move |_, _| {
            (200, account("claude:demo", state.clone(), None).to_string())
        });
        let mut args = ADD.to_vec();
        for reserve in reserves {
            args.extend(["--reserve", reserve]);
        }
        let out = quota(&api, "admin", &args);
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{stdout}{stderr}");
        assert_eq!(
            stdout,
            "claude:demo (anthropic-subscription): login vault_unreachable (pending); \
             reserve five-hour 0%, weekly 12.5%\n  no usage reading\n"
        );

        let requests = api.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(requests[0].path, "/v1/quota/accounts");
        let mut body = json!({"account": "claude:demo", "provider": "anthropic-subscription",
            "reason": "keep some back"});
        if let Some(wanted) = wanted {
            body["reserves"] = wanted;
        }
        assert_eq!(requests[0].json(), body);
    }
}

#[test]
fn add_refuses_a_reserve_it_cannot_send_before_any_request() {
    let api = StandIn::start(|_, _| (500, String::new()));
    let percent = "the percent is a number from 0 to 100";
    for (reserves, wanted) in [
        (
            &["daily=5"][..],
            &["\"daily\": use five-hour or weekly"][..],
        ),
        (
            &["five_hour=5"],
            &["\"five_hour\": use five-hour or weekly"],
        ),
        (&["weekly"], &["\"weekly\" is not <window>=<percent>"]),
        (&["weekly=5", "weekly=5"], &["names weekly twice"]),
        (&["weekly=-0.1"], &[percent]),
        (&["weekly=100.1"], &[percent]),
        (&["weekly=NaN"], &[percent]),
        (&["weekly=10%"], &[percent]),
        (&["five-hour="], &[percent]),
        // Every problem is named together.
        (
            &["daily=5", "weekly=x", "weekly=101", "five-hour=1"],
            &[
                "\"daily\"",
                "weekly=x:",
                "names weekly twice",
                "weekly=101:",
            ],
        ),
    ] {
        let mut args = ADD.to_vec();
        for reserve in reserves {
            args.extend(["--reserve", reserve]);
        }
        let out = quota(&api, "admin", &args);
        let (stdout, stderr) = text(&out);
        assert!(!out.status.success(), "{reserves:?}: {stdout}");
        for wanted in wanted {
            assert!(stderr.contains(wanted), "{reserves:?}: {stderr}");
        }
    }
    assert!(api.requests().is_empty());
}

/// Both windows, a weekly window alone, windows without a reset, and never read.
fn accounts(read_at: u64, age_minutes: u64) -> Value {
    let live = json!({"state": "live"});
    let window =
        |name: &str, used: f64| json!({"window": name, "used_percent": used, "resets_at": RESET});
    json!({"accounts": [
        account("claude:both", live.clone(), Some(json!({"read_at": read_at, "age_minutes": age_minutes,
            "windows": [window("five_hour", 12.5), window("weekly", 40.0)]}))),
        account("claude:week", live, Some(json!({"read_at": read_at, "age_minutes": age_minutes,
            "windows": [window("weekly", 7.0)]}))),
        account("claude:no-reset", json!({"state": "refused"}), Some(json!({"read_at": read_at, "age_minutes": age_minutes,
            "windows": [{"window": "five_hour", "used_percent": 0.0},
                {"window": "weekly:large", "used_percent": 3.0}]}))),
        account("claude:never", json!({"state": "vault_unreachable", "cause": "timeout"}), None),
    ]})
}

#[test]
fn list_prints_each_accounts_state_reserves_and_reading() {
    // Two hours and a half minute ago, so the age reads the same however slow the run is.
    let read_at = now() - 7_230;
    let api = StandIn::start(move |_, _| (200, accounts(read_at, 120).to_string()));
    let out = quota(&api, "read", &["account", "list"]);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}{stderr}");
    let at = time::OffsetDateTime::from_unix_timestamp(read_at as i64).unwrap();
    let read = format!(
        "  read 2h00m ago, at {} {:02}:{:02} UTC",
        at.date(),
        at.hour(),
        at.minute()
    );
    let reserve = "reserve five-hour 0%, weekly 12.5%";
    let wanted = [
        format!("claude:both (anthropic-subscription): login live; {reserve}"),
        read.clone(),
        "  five-hour 12.5% used, resets 2026-01-02 03:04 UTC".to_owned(),
        "  weekly 40% used, resets 2026-01-02 03:04 UTC".to_owned(),
        format!("claude:week (anthropic-subscription): login live; {reserve}"),
        read.clone(),
        "  weekly 7% used, resets 2026-01-02 03:04 UTC".to_owned(),
        format!("claude:no-reset (anthropic-subscription): login refused; {reserve}"),
        read,
        "  five-hour 0% used, no reset given".to_owned(),
        "  weekly:large 3% used, no reset given".to_owned(),
        format!(
            "claude:never (anthropic-subscription): login vault_unreachable (timeout); {reserve}"
        ),
        "  no usage reading".to_owned(),
    ];
    assert_eq!(stdout.lines().collect::<Vec<_>>(), wanted);
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        (requests[0].method.as_str(), requests[0].path.as_str()),
        ("GET", "/v1/quota/accounts")
    );
}

#[test]
fn list_as_json_is_the_apis_answer_with_each_readings_age() {
    let read_at = now() - 90;
    let api = StandIn::start(move |_, _| (200, accounts(read_at, 1).to_string()));
    let before = now();
    let out = quota(&api, "read", &["account", "list", "--json"]);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}{stderr}");
    let mut answer: Value = serde_json::from_str(&stdout).unwrap();
    for (n, account) in (answer["accounts"].as_array_mut().unwrap().iter_mut()).enumerate() {
        let age = account
            .as_object_mut()
            .unwrap()
            .remove("reading_age_seconds");
        match n {
            3 => assert_eq!(age, None),
            _ => assert!(
                (before - read_at..=now() - read_at).contains(&age.unwrap().as_u64().unwrap())
            ),
        }
    }
    assert_eq!(answer, accounts(read_at, 1));
}

#[test]
fn list_with_no_account_says_how_to_register_one() {
    let api = StandIn::start(|_, _| (200, json!({"accounts": []}).to_string()));
    let out = quota(&api, "read", &["account", "list"]);
    assert!(out.status.success());
    assert_eq!(
        text(&out).0,
        "no accounts: register one with cm quota account add\n"
    );
}

const RELOAD: &[&str] = &["credential", "reload", "codex", "--reason", "a new login"];

#[test]
fn reload_prints_the_state_its_cause_and_the_prefix() {
    for (answer, wanted) in [
        (
            json!({"account": "codex", "state": "live", "prefix": "1a2b3c4d"}),
            "codex: login live; read a login with sha256 1a2b3c4d\n",
        ),
        (
            json!({"account": "codex", "state": "refresh_failed", "cause": "no_answer",
                "prefix": "1a2b3c4d"}),
            "codex: login refresh_failed (no_answer); read a login with sha256 1a2b3c4d\n",
        ),
        // An emptied item is how a login is taken away, so this is an answer, not a failure.
        (
            json!({"account": "codex", "state": "needs_login"}),
            "codex: login needs_login; no login was read\n",
        ),
    ] {
        let given = answer.clone();
        let api = StandIn::start(move |_, _| (200, given.to_string()));
        let out = quota(&api, "admin", RELOAD);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(text(&out).0, wanted);
        let out = quota(&api, "admin", &[RELOAD, &["--json"]].concat());
        assert_eq!(
            serde_json::from_str::<Value>(&text(&out).0).unwrap(),
            answer
        );

        let requests = api.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "POST");
        assert_eq!(requests[0].path, "/v1/quota/credentials/reload");
        assert_eq!(
            requests[0].json(),
            json!({"account": "codex", "reason": "a new login"})
        );
    }
}

#[test]
fn a_reload_without_an_answer_is_sent_once_and_names_the_list() {
    for status in [None, Some(502)] {
        let api = StandIn::start_with(move |_, _| match status {
            Some(status) => Reply::Answer(status, String::new()),
            None => Reply::Disconnect,
        });
        let out = quota(&api, "admin", RELOAD);
        let (stdout, stderr) = text(&out);
        assert!(!out.status.success(), "{stdout}");
        assert!(stderr.contains("may have gone on"), "{stderr}");
        assert!(stderr.contains("cm quota account list"), "{stderr}");
        assert_eq!(api.requests().len(), 1);
    }
}

#[test]
#[ignore = "takes over a minute, the limit on every other call"]
fn a_reload_waits_longer_than_a_minute() {
    let answer = json!({"account": "codex", "state": "live", "prefix": "1a2b3c4d"}).to_string();
    let api = StandIn::start(move |_, _| {
        std::thread::sleep(std::time::Duration::from_secs(63));
        (200, answer.clone())
    });
    let out = quota(&api, "admin", RELOAD);
    assert!(out.status.success(), "{:?}", text(&out));
}

#[test]
fn the_apis_refusals_are_shown_in_its_words() {
    for (scope, args, status, code, sentence) in [
        (
            "admin",
            ADD,
            409,
            "provider_mismatch",
            "claude:demo is an anthropic-subscription account",
        ),
        (
            "read",
            &["account", "list"],
            403,
            "wrong_scope",
            "this needs a read token",
        ),
        (
            "admin",
            RELOAD,
            404,
            "unknown_account",
            "codex is not registered",
        ),
    ] {
        let api = StandIn::start(move |_, _| (status, problem(code, sentence)));
        let out = quota(&api, scope, args);
        assert!(!out.status.success(), "{args:?}");
        assert_eq!(text(&out).1, format!("cm: refused {code}: {sentence}\n"));
    }
}
