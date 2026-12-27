//! A refusal belongs to the actual account, even after the loop restarts.

use super::*;
use gauges::stamp;

pub(super) const CODEX: &str = r#"{"type":"turn.failed","error":{"message":"You've hit your usage limit. Please try again."}}"#;
pub(super) const CLAUDE: &str = r#"{"type":"result","is_error":true,"api_error_status":429,"api_error":"usage_limit_reached","result":"Limit reached. Try later.","usage":{"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}"#;
const LIMIT: &str = "the vendor refused: usage limit";

fn event(rig: &Rig, output: &str) {
    fs::write(rig.path("home/event"), output).unwrap();
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat >/dev/null
if mkdir "$HOME/first" 2>/dev/null; then
    cat "$HOME/event"
    exit 1
fi
echo '{"ask":"finished"}' > .cm/result.json
"#,
    );
}

// Keep the one slot occupied until the first worker reports, including slow checkouts.
fn serial(rig: &Rig) -> StandIn {
    one_at_a_time(
        rig.basic(vec![lane("build", &["one", "two", "three"], 1, 0)]),
        Api::answer,
    )
}

pub(super) fn one_at_a_time(state: Api, answer: fn(&Api, &Request) -> (u16, String)) -> StandIn {
    let busy = Cell::new(false);
    StandIn::start(move |req, _| {
        if req.path == DEMAND && busy.get() {
            return (200, json!({"lanes":[]}).to_string());
        }
        if req.path.ends_with("/starts") {
            busy.set(true);
        }
        if req.path.ends_with("/release") || req.path.ends_with("/asks") {
            busy.set(false);
        }
        answer(&state, req)
    })
}

pub(super) fn next_pass(api: &StandIn) {
    let next = requests(api, DEMAND).len() + 1;
    calls(api, DEMAND, next);
    calls(api, "/health", next);
}

fn configure(rig: &Rig, account: &str, until: &str) {
    let (harness, build, check) = if account == "codex" {
        ("codex-exec", "model-a", "model-b")
    } else {
        ("claude-print", "claude-model-a", "claude-model-b")
    };
    let profile = if account == "codex" {
        ""
    } else {
        "profiles = ['blue']"
    };
    rig.configure(&[
        ("build", harness, build, "high"),
        ("check", harness, check, "low"),
        ("other", "claude-print", "claude-model-c", "low"),
    ]);
    for name in ["blue", "green"] {
        create(&rig.path(&format!("home/.claude-{name}")));
    }
    rig.settings(&format!(
        r#"push_through = [{{account = "{account}", until = "{until}"}}]
gauge_override = [{{account = "{account}", used = 2, until = "{until}"}}]
{}{}{}{}"#,
        default_harnesses(),
        rig.lane_settings("build", profile),
        rig.lane_settings("check", profile),
        rig.lane_settings("other", "profiles = ['green']")
    ));
}

fn reading(rig: &Rig, account: &str, short: (u32, &str), week: (u32, &str)) {
    fs::write(
        rig.path(&format!("home/gauge-{account}.json")),
        json!([{"usage":{
            "primary":{"usedPercent":short.0,"resetsAt":short.1},
            "secondary":{"usedPercent":week.0,"resetsAt":week.1}
        }}])
        .to_string(),
    )
    .unwrap();
}

#[test]
fn claude_refusal_beats_push_through_until_the_later_reset() {
    pushed("claude:blue", CLAUDE, "Limit reached. Try later.");
}

#[test]
fn codex_refusal_beats_push_through_until_the_short_reset() {
    pushed(
        "codex",
        CODEX,
        "You've hit your usage limit. Please try again.",
    );
}

fn pushed(account: &str, output: &str, sentence: &str) {
    let rig = Rig::new();
    let until = stamp(rig.now + 3600);
    configure(&rig, account, &until);
    event(&rig, output);
    let reset = stamp(rig.now + 16);
    if account == "codex" {
        reading(&rig, account, (100, &reset), (96, &until));
    } else {
        reading(&rig, account, (101, &stamp(rig.now + 3)), (100, &reset));
    }
    let state = rig.basic(vec![]);
    let released = Cell::new(false);
    let attempts = Cell::new(2);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let room = |name: &str, n| {
                u32::from(state.starts.borrow().get(name).map_or(0, BTreeSet::len) < n)
            };
            let rows = if released.get() {
                vec![
                    lane("build", &["two"], room("build", 2), 0),
                    lane("check", &["three"], room("check", 1), 0),
                    lane("other", &["four"], room("other", 1), 0),
                ]
            } else {
                vec![lane("build", &["one", "two", "three"], room("build", 1), 0)]
            };
            return (200, json!({"lanes":rows}).to_string());
        }
        if req.path.ends_with("/release") {
            released.set(true);
            if req.json()["setup"] != true {
                attempts.set(attempts.get() + 1);
            }
            assert!(attempts.get() < 3, "would open a cap issue");
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    let body = calls(&api, "/release", 1)[0].json();
    assert_eq!(body["setup"], true);
    assert_eq!(body["reason"], format!("{account}: {sentence}"));
    if account != "codex" {
        assert_eq!(
            body["usage"],
            json!({"input_tokens":0,"cached_input_tokens":0,"output_tokens":0})
        );
    }
    next_pass(&api);
    next_pass(&api);
    let mut log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 2, "{log}");
    assert!(requests(&api, "/stalls").is_empty());
    assert!(requests(&api, "/claim-one/asks").is_empty());
    assert_eq!(requests(&api, "/release").len(), 1);
    let restarted = rig.run(&api, "1");
    next_pass(&api);
    calls(&api, "/claim-four/asks", 1);
    assert_eq!(requests(&api, "/starts").len(), 2);
    calls(&api, "/build/starts", 2);
    assert!(SystemTime::now() >= UNIX_EPOCH + Duration::from_secs(rig.now + 16));
    calls(&api, "/claim-two/asks", 1);
    calls(&api, "/claim-three/asks", 1);
    log += &text(&restarted.stop()).1;
    assert_eq!(log.matches(LIMIT).count(), 1, "{log}");
    assert!(
        log.contains(&format!("{account} held until {reset}: {LIMIT}")),
        "{log}"
    );
}

// Advance the age in the loop's own record without waiting half an hour.
pub(super) fn age(rig: &Rig, launch: &str, seconds: u64) {
    let dir = fs::read_dir(rig.path("state/cm/demo/refusals"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let file = dir.join(format!("{launch}.json"));
    let mut record: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    record["at"] = json!(SystemTime::now() - Duration::from_secs(seconds));
    fs::write(file, record.to_string()).unwrap();
}

#[test]
fn a_paid_refusal_charges_and_retries_after_thirty_minutes_despite_an_override() {
    let rig = Rig::new();
    configure(&rig, "codex", &stamp(rig.now + 3600));
    event(
        &rig,
        &format!(
            "{}\n{CODEX}",
            r#"{"type":"turn.completed","usage":{"input_tokens":12,"cached_input_tokens":0,"output_tokens":3}}"#
        ),
    );
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    let body = calls(&api, "/release", 1)[0].json();
    assert_ne!(body["setup"], true);
    assert_eq!(body["usage"]["input_tokens"], 12);
    next_pass(&api);
    let log = text(&runner.stop()).1;
    assert!(log.contains(LIMIT), "{log}");
    let start = &requests(&api, "/starts")[0].json();
    let launch = start["launch"].as_str().unwrap();
    fs::write(rig.path("home/gauge-codex.json"), "unread").unwrap();
    for (seconds, expected) in [(1770, 1), (1800, 2)] {
        age(&rig, launch, seconds);
        let passes = requests(&api, "/health").len();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", passes + 1);
        runner.stop();
        assert_eq!(requests(&api, "/starts").len(), expected);
    }
    calls(&api, "/claim-two/asks", 1);
}

#[test]
fn only_a_real_reading_below_both_limits_ends_the_hold_early() {
    let rig = Rig::new();
    let account = "claude:blue";
    let reset = stamp(rig.now + 3600);
    configure(&rig, account, &reset);
    event(
        &rig,
        &CLAUDE.replace("cache_read_input_tokens\":0", "cache_read_input_tokens\":5"),
    );
    reading(&rig, account, (100, &reset), (100, &reset));
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    let body = calls(&api, "/release", 1)[0].json();
    assert_ne!(body["setup"], true);
    assert_eq!(body["usage"]["cached_input_tokens"], 5);
    reading(&rig, account, (3, &reset), (100, &reset));
    next_pass(&api);
    fs::write(rig.path("home/gauge-claude:blue.json"), "unread").unwrap();
    next_pass(&api);
    assert_eq!(requests(&api, "/starts").len(), 1);
    reading(&rig, account, (3, &reset), (3, &reset));
    calls(&api, "/build/starts", 2);
    let log = text(&runner.stop()).1;
    calls(&api, "/claim-two/asks", 1);
    assert_eq!(log.matches(LIMIT).count(), 1, "{log}");
    reading(&rig, account, (100, &reset), (100, &reset));
    let restarted = rig.run(&api, "60");
    calls(&api, "/claim-three/asks", 1);
    restarted.stop();
}

#[test]
fn lookalikes_spend_attempts_and_do_not_hold() {
    for (account, output) in [
        (
            "claude:blue",
            CLAUDE.replace("usage_limit_reached", "other"),
        ),
        ("claude:blue", CLAUDE.replace("true", "false")),
        ("claude:blue", CLAUDE.replace("429", "400")),
        ("codex", CODEX.replace("You've", "quote: You've")),
        ("codex", json!({"verdict":"fix","findings":[{"row":"check","text":"You've hit your usage limit"}]}).to_string()),
        ("codex", format!("{CODEX}\nplain exit")),
        ("codex", String::new()),
    ] {
        eprintln!("checking {account} output {output:?}");
        let rig = Rig::new();
        configure(&rig, account, &stamp(rig.now + 3600));
        event(&rig, &output);
        // The ask frees the slot before we can stop the loop. Offer only these two cards.
        let state = rig.basic(vec![lane("build", &["one", "two"], 1, 0)]);
        let api = one_at_a_time(state, Api::answer);
        let runner = rig.run(&api, "1");
        let body = calls(&api, "/claim-one/release", 1)[0].json();
        assert_ne!(body["setup"], true, "{output}");
        calls(&api, "/claim-two/asks", 1);
        assert!(!text(&runner.stop()).1.contains(LIMIT));
        assert!(!saved(&rig));
        assert_eq!(requests(&api, "/claim-two/asks").len(), 1);
        let starts = requests(&api, "/starts");
        assert_eq!(starts.len(), 2);
        assert!(starts.iter().all(|req| req.path.ends_with("/build/starts")));
        let launch = &starts[1].json()["launch"];
        let claims: Vec<_> = requests(&api, "/claims")
            .iter()
            .map(Request::json)
            .filter(|claim| claim["launch"] == *launch)
            .collect();
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0]["card"], "two");
    }
}

#[test]
fn a_weekly_only_read_cannot_clear_a_full_primary_after_restart() {
    let rig = Rig::new();
    let reset = stamp(rig.now + 3600);
    configure(&rig, "codex", &reset);
    reading(&rig, "codex", (100, &reset), (3, &reset));
    event(&rig, CODEX);
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    calls(&api, "/release", 1);
    next_pass(&api);
    runner.stop();
    fs::write(
        rig.path("home/gauge-codex.json"),
        r#"[{"usage":{"secondary":{"usedPercent":3}}}]"#,
    )
    .unwrap();
    let runner = rig.run(&api, "1");
    next_pass(&api);
    assert_eq!(requests(&api, "/starts").len(), 1);
    reading(&rig, "codex", (3, &reset), (3, &reset));
    calls(&api, "/claim-two/asks", 1);
    runner.stop();
}

#[test]
fn the_primary_reset_cannot_release_a_week_without_a_reset() {
    let rig = Rig::new();
    let account = "claude:blue";
    let reset = stamp(rig.now + 3600);
    configure(&rig, account, &reset);
    let short = stamp(rig.now + 6);
    fs::write(
        rig.path("home/gauge-claude:blue.json"),
        json!([{"usage":{
            "primary":{"usedPercent":101,"resetsAt":short},
            "secondary":{"usedPercent":100}
        }}])
        .to_string(),
    )
    .unwrap();
    event(&rig, CLAUDE);
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    calls(&api, "/release", 1);
    next_pass(&api);
    let log = text(&runner.stop()).1;
    until(|| (SystemTime::now() >= UNIX_EPOCH + Duration::from_secs(rig.now + 6)).then_some(()));
    let runner = rig.run(&api, "1");
    next_pass(&api);
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(
        log.contains("held until the next reading below 100%"),
        "{log}"
    );
    reading(&rig, account, (3, &reset), (3, &reset));
    calls(&api, "/claim-two/asks", 1);
    runner.stop();
}

#[test]
fn a_valid_blocked_result_survives_and_the_refusal_still_holds() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
cat >/dev/null
echo '{{"verdict":"accept","findings":[],"blocked":"missing source"}}' > .cm/result.json
cat <<'EVENT'
{CODEX}
EVENT
exit 1
"#
        ),
    );
    let state = rig.basic(vec![lane("build", &["read", "again"], 1, 0)]);
    let api = one_at_a_time(state, |state, req| {
        if req.path.ends_with("/claims") {
            let mut reply = claimed(req, &state.base);
            reply["card_kind"] = json!("review");
            reply["judges"] = json!({"kind":"commit", "commit":state.base});
            return (200, reply.to_string());
        }
        state.reviewed(req).unwrap_or_else(|| state.answer(req))
    });
    let runner = rig.run(&api, "1");
    let body = calls(&api, "/release", 1)[0].json();
    assert_eq!(body["setup"], true);
    assert_eq!(
        body["reason"],
        "the reader could not check the subject: missing source"
    );
    next_pass(&api);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(log.contains(LIMIT), "{log}");
}

pub(super) fn paid_claude() -> String {
    let assistant = include_str!("claude/two-calls.jsonl")
        .lines()
        .nth(1)
        .unwrap();
    format!("{assistant}\n{CLAUDE}")
}

#[test]
fn assistant_tokens_before_a_zero_result_still_cost_an_attempt() {
    let rig = Rig::new();
    configure(&rig, "claude:blue", &stamp(rig.now + 3600));
    event(&rig, &paid_claude());
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    let body = calls(&api, "/release", 1)[0].json();
    next_pass(&api);
    let log = text(&runner.stop()).1;
    assert_ne!(body["setup"], true, "{body}");
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(log.contains(LIMIT), "{log}");
}

#[test]
fn a_failed_weekly_retry_keeps_the_first_primary_reset() {
    let rig = Rig::new();
    let reset = stamp(rig.now + 3600);
    configure(&rig, "codex", &reset);
    let partial = json!([{"usage":{"primary":{"usedPercent":100,"resetsAt":reset}}}]);
    tool(
        &rig.path("bin"),
        "codexbar",
        &format!(
            r#"
mkdir "$HOME/first-read" 2>/dev/null || exit 1
echo '{partial}'
"#
        ),
    );
    event(&rig, CODEX);
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    calls(&api, "/release", 1);
    next_pass(&api);
    let log = text(&runner.stop()).1;
    assert!(
        log.contains(&format!("codex held until {reset}: {LIMIT}")),
        "{log}"
    );
}

#[test]
fn a_later_full_reading_updates_the_deadline_without_repeating_the_refusal() {
    let rig = Rig::new();
    let reset = stamp(rig.now + 7200);
    configure(&rig, "codex", &reset);
    event(&rig, CODEX);
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    calls(&api, "/release", 1);
    next_pass(&api);
    let mut log = text(&runner.stop()).1;
    assert!(log.contains(LIMIT), "{log}");
    reading(&rig, "codex", (100, &reset), (3, &reset));
    let runner = rig.run(&api, "1");
    next_pass(&api);
    next_pass(&api);
    log += &text(&runner.stop()).1;
    assert_eq!(log.matches(LIMIT).count(), 1, "{log}");
    assert_eq!(
        log.matches(&format!("codex usage hold updated, held until {reset}"))
            .count(),
        1,
        "{log}"
    );
    assert_eq!(requests(&api, "/starts").len(), 1);
}

fn saved(rig: &Rig) -> bool {
    let Ok(dirs) = fs::read_dir(rig.path("state/cm/demo/refusals")) else {
        return false;
    };
    dirs.flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap())
        .any(|file| file.unwrap().path().extension() == Some("json".as_ref()))
}

#[test]
fn a_refusal_saved_during_the_spend_read_before_a_start_holds_it() {
    let rig = Rig::new();
    spend::limit(&rig, "5000");
    event(&rig, CODEX);
    let api = rig
        .basic(vec![lane("build", &["one", "two"], 2, 0)])
        .serve();
    // The pass, the first start, then the second.
    let release = api.hold(3, spend::spend_read);
    let runner = rig.run(&api, "60");
    until(|| saved(&rig).then_some(()));
    let reads = api
        .requests()
        .iter()
        .filter(|r| spend::spend_read(r))
        .count();
    assert_eq!(reads, 3);
    assert_eq!(requests(&api, "/starts").len(), 1);
    release.send(()).unwrap();
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(log.contains(LIMIT), "{log}");
}

#[test]
fn a_refusal_holds_its_account_while_its_run_is_still_being_sent() {
    let rig = Rig::new();
    event(&rig, CODEX);
    let state = rig.basic(vec![lane("build", &["one", "two"], 1, 0)]);
    let (started, ended) = (Cell::new(false), Cell::new(false));
    let api = StandIn::start(move |req, _| {
        // The one slot frees as the first worker sends its run.
        if req.path == DEMAND && started.get() && !ended.get() {
            return (200, json!({"lanes":[]}).to_string());
        }
        started.set(started.get() || req.path.ends_with("/starts"));
        ended.set(ended.get() || req.path.ends_with("/runs"));
        state.answer(req)
    });
    // Only the worker's own send. The loop sends the same run again at its next pass.
    let release = api.hold(1, |req| req.method == "POST" && req.path.ends_with("/runs"));
    let runner = rig.run(&api, "1");
    calls(&api, "/runs", 1);
    next_pass(&api);
    next_pass(&api);
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert!(requests(&api, "/release").is_empty());
    release.send(()).unwrap();
    calls(&api, "/release", 1);
    let log = text(&runner.stop()).1;
    assert!(log.contains(LIMIT), "{log}");
}

const EXPIRED: &str = r#"{"type":"result","is_error":true,"total_cost_usd":0,"api_error_status":null,"result":"Failed to authenticate: OAuth session expired and could not be refreshed"}"#;
pub(super) const REUSED: &str =
    r#"{"type":"turn.failed","error":{"message":"Authentication failed (refresh_token_reused)"}}"#;

#[test]
fn three_expired_logins_return_the_same_card_unspent_and_leave_the_lane_open() {
    let rig = Rig::new();
    configure(&rig, "claude:blue", &stamp(rig.now + 3600));
    fs::write(rig.path("home/event"), EXPIRED).unwrap();
    tool(&rig.path("bin"), "claude", r#"echo '{"loggedIn":true}'"#);
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat >/dev/null
for i in 1 2 3; do
    if mkdir "$HOME/try-$i" 2>/dev/null; then
        cat "$HOME/event"
        exit 1
    fi
done
echo '{"ask":"finished"}' > .cm/result.json
"#,
    );
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let busy = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let cards = if busy.get() {
                vec![]
            } else {
                vec![lane("build", &["one"], 1, 0)]
            };
            return (200, json!({"lanes":cards}).to_string());
        }
        if req.path.ends_with("/starts") {
            busy.set(true);
        }
        if req.path.ends_with("/release") {
            assert_eq!(req.json()["setup"], true, "would spend an attempt");
            busy.set(false);
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/claim-one/asks", 1);
    let log = text(&runner.stop()).1;
    let releases = requests(&api, "/claim-one/release");
    assert_eq!(releases.len(), 3, "{log}");
    for release in releases {
        assert_eq!(release.json()["reason"], "claude:blue: signed out");
    }
    assert_eq!(log.matches("claude auth login").count(), 3, "{log}");
    assert_eq!(log.matches("signed in again").count(), 3, "{log}");
    assert!(
        !log.contains("setup failing") && !log.contains(LIMIT),
        "{log}"
    );
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 4);
    for start in &starts[..3] {
        let launch = start.json()["launch"].as_str().unwrap().to_string();
        let path = rig.path(&format!("logs/build/{launch}.setup.json"));
        let setup: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(setup["setup"], "signed_out");
    }
}

#[test]
fn signed_out_worker_wins_over_a_reading_while_a_start_waits_and_recovers_after_restart() {
    let rig = Rig::new();
    spend::limit(&rig, "5000");
    event(&rig, REUSED);
    let api = rig
        .basic(vec![lane("build", &["one", "two"], 2, 0)])
        .serve();
    let release = api.hold(3, spend::spend_read);
    let runner = rig.run(&api, "1");
    until(|| saved(&rig).then_some(()));
    release.send(()).unwrap();
    let body = calls(&api, "/release", 1)[0].json();
    assert_eq!(body["setup"], true);
    assert_eq!(body["reason"], "codex: signed out");
    next_pass(&api);
    let mut log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert_eq!(
        fs::read_to_string(rig.path("home/gauge-calls"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    tool(
        &rig.path("bin"),
        "codex",
        r#"
test "$*" = "login status" || exit 2
echo 'Logged in using ChatGPT' >&2
"#,
    );
    let runner = rig.run(&api, "60");
    calls(&api, "/claim-two/asks", 1);
    log += &text(&runner.stop()).1;
    assert_eq!(log.matches("codex login --device-auth").count(), 1, "{log}");
    assert_eq!(log.matches("codex signed in again").count(), 1, "{log}");
}

#[test]
fn a_successful_reply_quoting_the_login_failure_does_not_hold_or_release() {
    let rig = Rig::new();
    configure(&rig, "claude:blue", &stamp(rig.now + 3600));
    let reply = EXPIRED.replace("true", "false");
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
cat >/dev/null
if mkdir "$HOME/quote" 2>/dev/null; then
    echo '{{"ask":"finished"}}' > .cm/result.json
    echo '{reply}'
    exit 0
fi
echo '{EXPIRED}'
exit 1
"#
        ),
    );
    let state = rig.basic(vec![lane("build", &["one", "two"], 1, 0)]);
    let api = one_at_a_time(state, Api::answer);
    let runner = rig.run(&api, "1");
    calls(&api, "/claim-one/asks", 1);
    let body = calls(&api, "/claim-two/release", 1)[0].json();
    next_pass(&api);
    let log = text(&runner.stop()).1;
    assert!(requests(&api, "/claim-one/release").is_empty());
    assert_eq!(body["setup"], true);
    assert_eq!(log.matches("claude auth login").count(), 1, "{log}");
}
