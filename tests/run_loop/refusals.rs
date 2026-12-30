//! A refusal belongs to the actual account, even after the loop restarts.

use super::*;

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

fn configure(rig: &Rig, account: &str) {
    if account != "codex" {
        rig.configure(&[("build", "claude-print", "claude-model-a", "high")]);
        create(&rig.path("home/.claude-blue"));
    }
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
    record["hold"] = json!({"New":{"primary":"Unknown","weekly":"Unknown"}});
    record["at"] = json!(SystemTime::now() - Duration::from_secs(seconds));
    fs::write(file, record.to_string()).unwrap();
}

#[test]
fn a_paid_refusal_charges_and_needs_both_thirty_minutes_and_a_clean_read() {
    let rig = Rig::new();
    configure(&rig, "codex");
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
    for (seconds, used, expected) in [(300, 1, 1), (1801, 100, 1), (1801, 1, 2)] {
        age(&rig, launch, seconds);
        fs::write(rig.path("home/gauge-codex.json"),json!([{"usage":{"primary":{"windowMinutes":300,"usedPercent":used},"secondary":{"usedPercent":2}}}]).to_string()).unwrap();
        let passes = requests(&api, "/health").len();
        let runner = rig.run(&api, "60");
        calls(&api, "/health", passes + 1);
        runner.stop();
        assert_eq!(requests(&api, "/starts").len(), expected);
        let login = &api.admissions().last().unwrap().json()["logins"][0];
        assert_eq!(login.get("refused_at").is_some(), expected == 1, "{login}");
    }
    calls(&api, "/claim-two/asks", 1);
}

#[test]
fn lookalikes_spend_attempts_and_do_not_hold() {
    let mut failure: Value = serde_json::from_str(EXPIRED).unwrap();
    failure["result"] = json!("The request timed out.");
    let free = failure.to_string();
    failure["total_cost_usd"] = json!(0.01);
    for (account, output) in [
        (
            "claude:blue",
            CLAUDE.replace("usage_limit_reached", "other"),
        ),
        ("claude:blue", CLAUDE.replace("true", "false")),
        ("claude:blue", CLAUDE.replace("429", "400")),
        ("claude:blue", failure.to_string()),
        ("claude:blue", free),
        ("codex", CODEX.replace("You've", "quote: You've")),
        ("codex", json!({"verdict":"fix","findings":[{"row":"check","text":"You've hit your usage limit"}]}).to_string()),
        ("codex", format!("{CODEX}\nplain exit")),
        ("codex", String::new()),
    ] {
        eprintln!("checking {account} output {output:?}");
        let rig = Rig::new();
        configure(&rig, account);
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
fn a_claude_limit_before_any_work_returns_the_card_unspent() {
    let rig = Rig::new();
    configure(&rig, "claude:blue");
    event(&rig, CLAUDE);
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    let body = calls(&api, "/claim-one/release", 1)[0].json();
    runner.stop();
    assert_eq!(body["reason"], "claude:blue: Limit reached. Try later.");
    assert_eq!(body["setup"], true, "{body}");
}

#[test]
fn assistant_tokens_before_a_zero_result_still_cost_an_attempt() {
    let rig = Rig::new();
    configure(&rig, "claude:blue");
    let stream = paid_claude();
    let (paid, limit) = stream.split_once('\n').unwrap();
    let result: Value = serde_json::from_str(limit).unwrap();
    let reply = json!({
        "type": "assistant",
        "message": {
            "id": "msg_2",
            "role": "assistant",
            "content": [{"type": "text", "text": result["result"]}],
            "usage": result["usage"]
        }
    });
    event(&rig, &format!("{paid}\n{reply}\n{limit}"));
    let api = serial(&rig);
    let runner = rig.run(&api, "1");
    let body = calls(&api, "/release", 1)[0].json();
    next_pass(&api);
    let log = text(&runner.stop()).1;
    assert_ne!(body["setup"], true, "{body}");
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(log.contains(LIMIT), "{log}");
}

fn saved(rig: &Rig) -> bool {
    let Ok(dirs) = fs::read_dir(rig.path("state/cm/demo/refusals")) else {
        return false;
    };
    dirs.flat_map(|dir| fs::read_dir(dir.unwrap().path()).unwrap())
        .any(|file| file.unwrap().path().extension() == Some("json".as_ref()))
}

#[test]
fn a_refusal_saved_during_admission_holds_the_start() {
    let rig = Rig::new();
    spend::limit(&rig, "5000");
    event(&rig, CODEX);
    let api = rig
        .basic(vec![lane("build", &["one", "two"], 2, 0)])
        .serve();
    let release = api.hold(2, |r| r.path.ends_with("/quota/admit"));
    let runner = rig.run(&api, "60");
    until(|| saved(&rig).then_some(()));
    assert_eq!(api.admissions().len(), 2);
    assert_eq!(requests(&api, "/starts").len(), 1);
    release.send(()).unwrap();
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert!(log.contains("refused during setup"), "{log}");
}

#[test]
fn a_refusal_holds_its_account_while_its_run_is_still_being_sent() {
    let rig = Rig::new();
    event(&rig, CODEX);
    let api = rig
        .basic(vec![lane("build", &["one", "two"], 1, 0)])
        .serve();
    // Keep the first pass at health after the start. Otherwise the next pass can
    // retry the outbox entry before the worker posts it and block before demand.
    let resume = api.hold(1, |req| req.path == "/health");
    let release = api.hold(1, |req| req.method == "POST" && req.path.ends_with("/runs"));
    let runner = rig.run(&api, "1");
    let run = calls(&api, "/runs", 1)[0].json();
    resume.send(()).unwrap();
    next_pass(&api);
    next_pass(&api);
    assert_eq!(requests(&api, "/runs")[1].json(), run);
    for admission in &api.admissions()[1..3] {
        let login = &admission.json()["logins"][0];
        assert_eq!(login["account"], "codex");
        assert!(login["refused_at"].is_number(), "{login}");
    }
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
    configure(&rig, "claude:blue");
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
    let release = api.hold(2, |r| r.path.ends_with("/quota/admit"));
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
    configure(&rig, "claude:blue");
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

#[test]
fn the_latest_old_worker_record_supersedes_a_cached_clean_sample() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["a", "b"], 1, 0)]).serve();
    let runner = rig.run(&api, "2");
    calls(&api, "/health", 1);
    let first = api.admissions()[0].json();
    let dir = fs::read_dir(rig.path("state/cm/demo/refusals"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let now = SystemTime::now();
    for (name, at) in [("z", now - Duration::from_secs(60)), ("a", now)] {
        let record = json!({"account":"codex","at":at,"used_tokens":false,"hold":{"New":{"primary":"Unknown","weekly":"Unknown"}}});
        fs::write(dir.join(format!("{name}.json")), record.to_string()).unwrap();
    }
    calls(&api, "/health", 2);
    calls(&api, "/asks", 1);
    runner.stop();
    let second = api.admissions()[1].json();
    assert_eq!(
        second["logins"][0]["refused_at"],
        now.duration_since(UNIX_EPOCH).unwrap().as_secs()
    );
    assert_eq!(
        first["logins"][0]["reading"],
        second["logins"][0]["reading"]
    );
    assert_eq!(requests(&api, "/starts").len(), 1);
}
