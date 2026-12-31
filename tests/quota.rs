//! `cm quota` against the stand-in: what registering or changing an account sends, how the accounts are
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

fn account(name: &str, place: u64, credential: Value, reading: Option<Value>) -> Value {
    let mut account = json!({"account": name, "provider": "anthropic-subscription",
        "place": place, "logins": [],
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
            (
                200,
                account("claude:demo", 1, state.clone(), None).to_string(),
            )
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
             place 1; reserve five-hour 0%, weekly 12.5%\n  no temporary setting\n  no usage reading\n"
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

const SET: &[&str] = &["set", "claude:demo", "--reason", "rotation"];

#[test]
fn set_posts_only_the_requested_changes_as_admin() {
    for (flags, mut body) in [
        (
            &["--first", "--until", "reset"][..],
            json!({"place": "first", "until": "reset"}),
        ),
        (
            &["--reserve", "five-hour=100", "--reserve", "weekly=100"],
            json!({"reserves": {"five_hour": 100.0, "weekly": 100.0}}),
        ),
        (
            &["--reserve", "weekly=50"],
            json!({"reserves": {"weekly": 50.0}}),
        ),
        (
            &["--first", "--reserve", "weekly=3", "--until", "reset"],
            json!({"place": "first", "reserves": {"weekly": 3.0}, "until": "reset"}),
        ),
        (&["--past-full"], json!({"past_full": true})),
        (
            &["--past-full", "--last", "--reserve", "five-hour=0"],
            json!({"past_full": true, "place": "last", "reserves": {"five_hour": 0.0}}),
        ),
        (
            &["--last", "--until", "2030-01-02T03:04:05+02:00"],
            json!({"place": "last", "until": "2030-01-02T03:04:05+02:00"}),
        ),
        (&["--until", "now"], json!({"until": "now"})),
    ] {
        let answer = account("claude:demo", 1, json!({"state": "live"}), None);
        let response = answer.to_string();
        let api = StandIn::start(move |_, _| (200, response.clone()));
        let out = quota(&api, "admin", &[SET, flags, &["--json"]].concat());
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{flags:?}: {stdout}{stderr}");
        assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap(), answer);

        let requests = api.requests();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/v1/quota/set");
        // The only token in this test's folder is the admin token.
        assert!(request.header("authorization").is_some());
        body["account"] = json!("claude:demo");
        body["reason"] = json!("rotation");
        assert_eq!(request.json(), body, "{flags:?}");
    }
}

#[test]
fn set_refuses_empty_or_conflicting_changes_before_any_request() {
    let api = StandIn::start(|_, _| (500, String::new()));
    let empty = "nothing to change: give --first, --last, --reserve, --past-full or --until now";
    let places = "choose only one of --first and --last";
    let twice = "--reserve names weekly twice: give it once";
    let clear = "use --until now alone to end the temporary setting";
    for (flags, wanted) in [
        (&[][..], empty),
        (&["--until", "reset"], empty),
        (&["--first", "--last"], places),
        (&["--reserve", "weekly=10", "--reserve", "weekly=20"], twice),
        (&["--past-full", "--until", "now"], clear),
    ] {
        let out = quota(&api, "admin", &[SET, flags].concat());
        assert!(!out.status.success(), "{flags:?}");
        assert!(text(&out).1.contains(wanted), "{:?}", text(&out));
    }
    let conflicts = [
        "--first",
        "--last",
        "--until",
        "now",
        "--reserve",
        "weekly=10",
        "--reserve",
        "weekly=20",
    ];
    let out = quota(&api, "admin", &[SET, &conflicts].concat());
    assert!(!out.status.success());
    assert_eq!(text(&out).1, format!("cm: {places}; {clear}; {twice}\n"));
    let missing = quota(&api, "admin", &["set", "claude:demo", "--last"]);
    assert!(!missing.status.success());
    assert!(text(&missing).1.contains("--reason"));
    assert!(api.requests().is_empty());
}

#[test]
fn quota_help_explains_idle_and_paid_use_and_the_set_example_runs() {
    let mut answer = account("claude:demo", 1, json!({"state": "live"}), None);
    answer["temporary"] = json!({"place": "first", "reserves": {}, "past_full": false,
        "until": "2030-01-02T03:04:00Z", "reason": "rotation"});
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/v1/quota/set" => (200, answer.to_string()),
        "/v1/quota/accounts" => (200, json!({"accounts": [answer]}).to_string()),
        _ => (404, String::new()),
    });
    let help = |args: &[&str]| {
        let out = quota(&api, "admin", args);
        assert!(out.status.success(), "{:?}", text(&out));
        text(&out).0
    };
    let top = help(&["--help"]);
    let set = help(&["set", "--help"]);
    assert!(help(&["account", "add", "--help"]).contains("cm quota set"));
    for line in [
        "stand until changed unless you give --until or --past-full",
        "--until now ends the temporary setting",
        "--reserve five-hour=100 --reserve weekly=100 with no active --past-full",
        "only when its window is reported",
        "Check both reserves are in force with cm quota account list",
        "A temporary setting can override standing reserves",
        "--past-full can spend money beyond the subscription",
        "requires the owner's word for that login",
        "place or reserves given with --past-full expire with it, by default at the weekly reset",
        "never lifts the five-hour limit",
        "See paid usage in cm quota account list",
    ] {
        assert!(set.contains(line), "missing {line:?} in {set}");
    }
    let example = set
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("cm quota set "))
        .unwrap();
    assert!(top.contains(example));
    assert!(
        top.lines()
            .any(|line| line.trim_start().starts_with("set "))
    );
    let args: Vec<_> = example.split_whitespace().skip(2).collect();
    let out = quota(&api, "admin", &args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        api.requests()[0].json(),
        json!({
            "account": "claude:demo", "place": "first", "until": "reset", "reason": "rotation"
        })
    );
    let listed = quota(&api, "read", &["account", "list"]);
    assert!(listed.status.success());
    assert_eq!(out.stdout, listed.stdout);
    assert!(
        text(&out)
            .0
            .contains("temporary until 2030-01-02T03:04:00Z; first")
    );
}

#[test]
fn list_and_set_show_paid_credit_after_the_windows_and_keep_it_in_json() {
    let reading = quota::paid_reading(now() - 390);
    let answer = account(
        "claude:demo",
        1,
        json!({"state": "live"}),
        Some(reading.clone()),
    );
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        "/v1/quota/set" => (200, answer.to_string()),
        "/v1/quota/accounts" => (200, json!({"accounts": [answer]}).to_string()),
        _ => (404, String::new()),
    });
    for (scope, args) in [
        ("read", vec!["account", "list"]),
        ("admin", [SET, &["--past-full"]].concat()),
    ] {
        let out = quota(&api, scope, &args);
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{stdout}{stderr}");
        assert!(
            stdout.ends_with(
                "  weekly 100% used, no reset given\n  credit $12.40 of $1,000.00 used\n"
            ),
            "{stdout}"
        );
        let out = quota(&api, scope, &[args.as_slice(), &["--json"]].concat());
        assert!(out.status.success(), "{:?}", text(&out));
        let result: Value = serde_json::from_slice(&out.stdout).unwrap();
        let row = if scope == "read" {
            &result["accounts"][0]
        } else {
            &result
        };
        assert_eq!(row["reading"], reading);
    }
    assert_eq!(api.requests().len(), 4);
}

#[test]
fn list_distinguishes_credit_states_units_and_reading_times_per_login() {
    let mut rows = Vec::new();
    for (name, fields) in [
        ("small", json!({"usd_cents":true, "used_credits":7.0})),
        (
            "zero",
            json!({"usd_cents":true, "used_credits":0.0, "monthly_limit":123456789.0}),
        ),
        ("off", json!({"enabled":false})),
        ("unknown", json!({"usd_cents":true, "monthly_limit":500.0})),
        ("no-amounts", json!({})),
        (
            "raw",
            json!({"usd_cents":false, "used_credits":12.345, "monthly_limit":400.0}),
        ),
        ("unspecified", json!({"used_credits":37.5})),
        (
            "earlier",
            json!({"read_at":RESET - 600, "age_minutes":16, "used_credits":9.0}),
        ),
        (
            "stale",
            json!({"read_at":RESET - 7200, "age_minutes":126, "freshness":"unread",
            "usd_cents":true, "used_credits":115.0}),
        ),
    ] {
        let mut credit =
            json!({"read_at":RESET, "age_minutes":6, "freshness":"fresh", "enabled":true});
        for (key, value) in fields.as_object().unwrap() {
            credit[key] = value.clone();
        }
        rows.push(account(
            &format!("claude:{name}"),
            rows.len() as u64 + 1,
            json!({"state":"live"}),
            Some(json!({"read_at":RESET, "age_minutes":6, "windows":[], "credit":credit})),
        ));
    }
    let mut codex = account(
        "codex",
        1,
        json!({"state":"live"}),
        Some(json!({
            "read_at":RESET, "age_minutes":6, "windows":[{"window":"weekly","used_percent":5.0}]
        })),
    );
    codex["provider"] = json!("openai-chatgpt-subscription");
    rows.push(codex);
    let api = StandIn::start(move |_, _| (200, json!({"accounts":rows}).to_string()));
    let out = quota(&api, "read", &["account", "list"]);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}{stderr}");
    assert_eq!(
        stdout
            .lines()
            .filter(|line| line.starts_with("  credit"))
            .collect::<Vec<_>>(),
        [
            "  credit $0.07 used, no monthly limit",
            "  credit $0.00 of $1,234,567.89 used",
            "  credit off",
            "  credit usage unknown, monthly limit $5.00",
            "  credit usage unknown, no monthly limit",
            "  credit 12.345 of 400 used",
            "  credit 37.5 used, no monthly limit",
            "  credit 9 used, no monthly limit, last read 16m ago, at 2026-01-02 02:54 UTC",
            "  credit $1.15 used, no monthly limit, unread, last read 2h06m ago, at 2026-01-02 01:04 UTC",
        ]
    );
    assert!(
        stdout.ends_with("  weekly 5% used, no reset given\n"),
        "{stdout}"
    );
}

/// Both windows, a weekly window alone, windows without a reset, and never read.
fn accounts(read_at: u64, age_minutes: u64) -> Value {
    let live = json!({"state": "live"});
    let window =
        |name: &str, used: f64| json!({"window": name, "used_percent": used, "resets_at": RESET});
    let reading = |windows: Value| {
        Some(json!({
            "read_at": read_at, "age_minutes": age_minutes, "windows": windows
        }))
    };
    let mut both = account(
        "claude:both",
        1,
        live.clone(),
        reading(json!([window("five_hour", 12.5), window("weekly", 40.0)])),
    );
    both["reserves"]["weekly"] = json!(3.0);
    both["temporary"] = json!({"place": "first", "reserves": {"weekly": 3.0},
        "past_full": true, "until": "2026-01-02T03:04:00Z", "reason": "finish a batch"});
    let mut never = account(
        "claude:never",
        4,
        json!({"state": "vault_unreachable", "cause": "timeout"}),
        None,
    );
    never["logins"] = json!([
        {"machine": "spruce", "state": "signed_out", "reported_at": 1000},
        {"machine": "pine", "state": "works", "reported_at": 1001},
        {"machine": "fir", "state": "signed_out", "reported_at": 1002}
    ]);
    never["temporary"] = json!({"reserves": {"five_hour": 0.0}, "past_full": false,
        "until": "2026-01-03T03:04:00Z", "reason": "use the morning"});
    json!({"accounts": [
        both,
        account("claude:week", 2, live, reading(json!([window("weekly", 7.0)]))),
        account("claude:no-reset", 3, json!({"state": "refused"}), reading(json!([
            {"window": "five_hour", "used_percent": 0.0},
            {"window": "weekly:large", "used_percent": 3.0}
        ]))),
        never,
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
        "claude:both (anthropic-subscription): login live; place 1; reserve five-hour 0%, weekly 3%".to_owned(),
        "  temporary until 2026-01-02T03:04:00Z; first; reserve weekly 3%; past-full on; finish a batch".to_owned(),
        read.clone(),
        "  five-hour 12.5% used, resets 2026-01-02 03:04 UTC".to_owned(),
        "  weekly 40% used, resets 2026-01-02 03:04 UTC".to_owned(),
        format!("claude:week (anthropic-subscription): login live; place 2; {reserve}"),
        "  no temporary setting".to_owned(),
        read.clone(),
        "  weekly 7% used, resets 2026-01-02 03:04 UTC".to_owned(),
        format!("claude:no-reset (anthropic-subscription): login refused; place 3; {reserve}"),
        "  no temporary setting".to_owned(),
        read,
        "  five-hour 0% used, no reset given".to_owned(),
        "  weekly:large 3% used, no reset given".to_owned(),
        format!(
            "claude:never (anthropic-subscription): login vault_unreachable (timeout); place 4; {reserve}"
        ),
        "  temporary until 2026-01-03T03:04:00Z; reserve five-hour 0%; past-full off; use the morning".to_owned(),
        "  signed out on spruce".to_owned(),
        "  signed out on fir".to_owned(),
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
    let expected = accounts(read_at, 1);
    let response = expected.to_string();
    let api = StandIn::start(move |_, _| (200, response.clone()));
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
    assert_eq!(answer, expected);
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
            &["set", "claude:demo", "--first", "--reason", "rotation"],
            404,
            "unknown_account",
            "claude:demo is not registered",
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
