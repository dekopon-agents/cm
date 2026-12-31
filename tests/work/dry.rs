//! `cm work --until-dry`: one card after another, and what ends it.

use super::*;
use common::telemetry::{attribute, child_of, collector, spans};

/// A harness that submits a change of its own.
const SUBMITS: &str = r#"cat > /dev/null
echo "worker's own output"
pwd > src.txt
printf '{"summary":"Change src"}' > .cm/result.json"#;

/// A harness that leaves no result, so its claim is given back.
const LEAVES_NOTHING: &str = "cat > /dev/null";

/// A lane that hands out a claim for each of `cards`, then answers `after`. Its board says
/// `paused`.
struct Lane {
    op: Operator,
    api: StandIn,
}

const EMPTY: (u16, &str, &str) = (409, "nothing_claimable", "nothing on lane-a");

impl Lane {
    fn new(cards: &'static [&'static str], after: (u16, &str, &str), paused: bool) -> Self {
        let op = Operator::new(false, FILES);
        forge(op.dir.path(), OPENS_ONE);
        let base = op.claim();
        let after = (after.0, problem(after.1, after.2));
        let (store, runs) = (std::sync::Mutex::new(Store::default()), RunStore::default());
        let given = std::cell::Cell::new(0);
        let board_available = op.path("board-available");
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                return started(req);
            }
            if req.path.ends_with("/claims") {
                let n = given.replace(given.get() + 1);
                return cards.get(n).map_or(after.clone(), |card| {
                    let mut claim = base.clone();
                    claim["card"] = json!(card);
                    claim["claim"] = json!(format!("claim-{n}"));
                    claim["target"]["branch"] = json!(format!("card/demo/{card}-{n}"));
                    (200, claim.to_string())
                });
            }
            if board_read(req) {
                if !board_available.exists() {
                    return (503, problem("unavailable", "board offline"));
                }
                let mut board: Value = serde_json::from_str(&empty_board()).unwrap();
                board["lanes"] = json!([{"lane": "other", "paused": !paused},
                    {"lane": "Lane-A", "paused": paused}]);
                return (200, board.to_string());
            }
            if req.path.starts_with("/v1/epochs/demo/runs") {
                return runs.answer(req);
            }
            if let Some(answer) = store.lock().unwrap().answer(req) {
                return answer;
            }
            match req.path.rsplit('/').next() {
                Some("release") => (200, receipt("released")),
                _ => (200, receipt("asked")),
            }
        });
        Self { op, api }
    }

    fn harness(self, script: &str) -> Self {
        tool(&self.op.path("bin"), "harness", script);
        self
    }

    /// With a readable board to tell a paused lane from an empty one.
    fn reads(self) -> Self {
        std::fs::write(self.op.path("board-available"), "").unwrap();
        self
    }

    fn run(&self, args: &[&str]) -> Output {
        self.op
            .work(&self.api)
            .arg("--until-dry")
            .args(args)
            .output()
            .unwrap()
    }

    fn sent(&self, end: &str) -> Vec<Request> {
        let sent = self.api.requests();
        sent.into_iter()
            .filter(|req| req.path.ends_with(end))
            .collect()
    }
}

fn lines(out: &Output) -> Vec<String> {
    text(out).0.lines().map(str::to_owned).collect()
}

#[test]
fn until_dry_works_two_cards_and_ends_on_the_empty_lane() {
    let lane = Lane::new(&["card-1", "card-2"], EMPTY, false)
        .harness(SUBMITS)
        .reads();
    let out = lane.run(&[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        lines(&out),
        [
            "card-1: submission, 0 min",
            "card-2: submission, 0 min",
            "lane-a is empty: no card on it can be claimed now",
        ]
    );
    let stderr = text(&out).1;
    for told in [
        "claimed card-1 (generation 1)",
        "claimed card-2 (generation 1)",
        "receipt.kind=submitted",
        "worker's own output",
    ] {
        assert!(stderr.contains(told), "no {told}: {stderr}");
    }
    let results = lane.sent("/result");
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|r| r.json()["kind"] == "submission"));
    // Each card has its own launch, recorded before its claim, and its own clone.
    let (starts, claims) = (lane.sent("/starts"), lane.sent("/claims"));
    assert_eq!((starts.len(), claims.len()), (3, 3));
    let clones: Vec<PathBuf> = starts.iter().map(|r| lane.op.clone_of(r)).collect();
    for (start, claim) in starts.iter().zip(&claims) {
        assert_eq!(start.json()["launch"], claim.json()["launch"]);
    }
    assert_ne!(clones[0], clones[1]);
    assert!(clones[0].join(".cm/claim.json").is_file());
    assert!(clones[1].join(".cm/claim.json").is_file());
    assert!(
        !clones[2].exists(),
        "a start that claimed nothing left a clone"
    );
}

#[test]
fn until_dry_with_json_prints_one_object_a_line() {
    let lane = Lane::new(&["card-1", "card-2"], EMPTY, false).reads();
    tool(
        &lane.op.path("bin"),
        "harness",
        &format!(
            "if test -e \"$HOME/once\"; then {LEAVES_NOTHING}; else touch \"$HOME/once\"\n{SUBMITS}\nfi"
        ),
    );
    let out = lane.run(&["--json"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said: Vec<Value> = lines(&out)
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let launch = |n: usize| lane.sent("/starts")[n].json()["launch"].clone();
    assert_eq!(said.len(), 3, "{said:?}");
    assert_eq!(
        said[0],
        json!({"card": "card-1", "launch": launch(0), "reported": "submission", "minutes": 0})
    );
    assert_eq!(said[1]["reported"], "given back");
    assert!(said[1]["reason"].as_str().unwrap().contains("result.json"));
    assert_eq!(
        said[2],
        json!({"ended": "empty", "lane": "lane-a", "cards": 2,
            "why": "lane-a is empty: no card on it can be claimed now"})
    );
}

#[test]
fn until_dry_stops_at_its_limits_and_never_cuts_a_card() {
    let slow = format!("sleep 1.1\n{SUBMITS}");
    for (args, script, last) in [
        (
            ["--cards", "1"],
            SUBMITS,
            "stopped on lane-a: --cards 1 is reached",
        ),
        (
            ["--for", "1s"],
            slow.as_str(),
            "stopped on lane-a: the time --for gives has passed",
        ),
    ] {
        let lane = Lane::new(&["card-1", "card-2"], EMPTY, false).harness(script);
        let out = lane.run(&args);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(lines(&out), ["card-1: submission, 0 min", last]);
        assert_eq!(lane.sent("/result").len(), 1);
        // Nothing is started that is not worked.
        assert_eq!(lane.sent("/starts").len(), 1);
    }
}

#[test]
fn until_dry_says_whether_the_lane_is_paused_full_or_neither_can_be_told() {
    let full = (409, "lane_full", "2 of 2 claims are open");
    let unknown = "nothing claimable on lane-a: the lane may be empty, waiting or paused";
    for (after, paused, reads, last) in [
        (
            EMPTY,
            true,
            true,
            "lane-a is paused: no card on it can be claimed",
        ),
        (EMPTY, true, false, unknown),
        (EMPTY, false, false, unknown),
        (full, false, false, "lane-a is full: 2 of 2 claims are open"),
    ] {
        let mut lane = Lane::new(&[], after, paused);
        if reads {
            lane = lane.reads();
        }
        let out = lane.run(&[]);
        assert!(out.status.success(), "{last}: {:?}", text(&out));
        assert_eq!(lines(&out), [last]);
        assert_eq!(lane.sent("/starts").len(), 1);
        assert_eq!(
            text(&out)
                .1
                .contains("could not read whether lane-a is paused"),
            last == unknown
        );
    }
}

#[test]
fn until_dry_ends_on_a_lane_with_only_capped_cards() {
    let op = Operator::new(false, FILES);
    let api = StandIn::start(|req, _| match req.path.ends_with("/starts") {
        true => started(req),
        false => (
            200,
            json!({"kind": "capped", "repeated": false, "bugs": ["bug-1"]}).to_string(),
        ),
    });
    let lane = Lane { op, api };
    let out = lane.run(&[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        lines(&out),
        ["nothing claimable on lane-a: only cards at their attempt cap, filed bug-1"]
    );
    assert_eq!(lane.sent("/claims").len(), 1);
}

/// The first is a worker that leaves no result, the second a clone that cannot be made: cm
/// gives back both, one as a report and one as a stop of its own.
#[test]
fn until_dry_ends_with_an_error_after_two_claims_in_a_row_given_back() {
    let lane = Lane::new(&["card-1", "card-2", "card-3"], EMPTY, false)
        .harness(&format!("{LEAVES_NOTHING}\nrm \"$HOME/github/o/r.git\""));
    let out = lane.run(&[]);
    let (_, stderr) = text(&out);
    assert!(!out.status.success(), "{stderr}");
    let said = lines(&out);
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said[0].starts_with("card-1: given back, 0 min: "),
        "{said:?}"
    );
    assert!(
        said[1].starts_with("card-2: given back, 0 min: "),
        "{said:?}"
    );
    assert_eq!(lane.sent("/release").len(), 2);
    let starts = lane.sent("/starts");
    assert_eq!(starts.len(), 2);
    let last = stderr.lines().last().unwrap();
    for (card, start) in ["card-1", "card-2"].iter().zip(&starts) {
        let launch = start.json()["launch"].as_str().unwrap().to_owned();
        assert!(
            last.contains(&format!("{card} (launch {launch}): ")),
            "{last}"
        );
    }
    assert!(
        last.contains("wrong with this machine, not with the cards"),
        "{last}"
    );
}

#[test]
fn until_dry_goes_on_when_a_report_comes_between_two_claims_given_back() {
    let cards = &["card-1", "card-2", "card-1", "card-3"];
    let lane = Lane::new(cards, EMPTY, false).reads().harness(&format!(
        "echo >> \"$HOME/runs\"\nif test $(($(wc -l < \"$HOME/runs\") % 2)) -eq 1; then {LEAVES_NOTHING}; else {ASKS}; fi"
    ));
    let out = lane.run(&[]);
    assert!(out.status.success(), "{:?}", text(&out));
    let said = lines(&out);
    assert_eq!(said.len(), 5, "{said:?}");
    assert_eq!(said[1], "card-2: ask, 0 min");
    assert!(
        said[2].starts_with("card-1: given back, 0 min: "),
        "{said:?}"
    );
    assert_eq!(said[3], "card-3: ask, 0 min");
}

const ASKS: &str = r#"cat > /dev/null; printf '{"ask":"Which one?"}' > .cm/result.json"#;

/// An account over its ceiling and a report left unsent end it as they end `cm work`.
#[test]
fn until_dry_ends_with_the_error_that_ends_cm_work() {
    let lane = Lane::new(&["card-1"], EMPTY, false);
    lane.op.gauge("codex", None, &weekly(95, None));
    let out = lane.run(&[]);
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("codex weekly gauge"),
        "{:?}",
        text(&out)
    );
    assert!(lines(&out).is_empty());
    assert!(lane.api.other_requests().is_empty());

    let op = Operator::new(false, FILES);
    let claim = op.claim();
    let api = StandIn::start(move |req, _| match req.path.rsplit('/').next() {
        Some("starts") => started(req),
        Some("claims") => (200, claim.to_string()),
        _ => (503, problem("store", "no answer")),
    });
    let lane = Lane { op, api };
    let out = lane
        .op
        .work(&lane.api)
        .arg("--until-dry")
        .env("CM_PATIENCE_SECONDS", "0")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(last_line(&out).starts_with("unsent: "), "{:?}", text(&out));
    assert_eq!(lane.sent("/claims").len(), 1);
}

#[test]
fn until_dry_takes_no_launch_card_folder_or_command_and_its_limits_need_it() {
    let op = Operator::new(false, FILES);
    let api = StandIn::start(|req, _| started(req));
    for args in [
        &["--until-dry", "--launch", "recorded"][..],
        &["--until-dry", "--card", "card-1"],
        &["--until-dry", "--worktree", "work"],
        &["--until-dry", "--", "harness"],
        &["--until-dry", "--cards", "0"],
        &["--until-dry", "--for", "0m"],
        &["--until-dry", "--for=-1h"],
        &["--until-dry", "--for", "soon"],
        &["--cards", "1"],
        &["--for", "1h"],
    ] {
        let out = op.work(&api).args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}: {:?}", text(&out));
    }
    let out = op
        .cmd(&api)
        .args(["work", "--resend", "--until-dry", "--worktree", "work"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{:?}", text(&out));
    assert!(api.requests().is_empty());
}

#[test]
fn until_dry_traces_each_card_under_its_own_launch() {
    let lane = Lane::new(&["card-1", "card-2"], EMPTY, false);
    let otlp = collector();
    let out = lane
        .op
        .work(&lane.api)
        .arg("--until-dry")
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let all = spans(&otlp, "/v1/traces", "Do the work.");
    let mut traces = Vec::new();
    for start in &lane.sent("/starts")[..2] {
        let launch = start.json()["launch"].clone();
        let of = |name: &str| {
            let mut found = all.iter().filter(|span| {
                span["name"] == name && attribute(span, "cm.launch_id")["stringValue"] == launch
            });
            found
                .next()
                .unwrap_or_else(|| panic!("no {name}: {all:#?}"))
        };
        let first = of("cm.start");
        child_of(of("cm.worker"), first);
        child_of(of("cm.ask"), of("cm.worker"));
        traces.push(first["traceId"].clone());
    }
    assert_ne!(traces[0], traces[1]);
}

#[test]
fn until_dry_rechecks_a_refused_codex_before_a_stale_gauge() {
    let lane = Lane::new(&["card-1", "card-1"], EMPTY, false).harness(
        r#"cat >/dev/null
touch "$HOME/refused"
echo '{"type":"turn.failed","error":{"code":"refresh_token_reused"}}'
exit 1"#,
    );
    tool(
        &lane.op.path("bin"),
        "codex",
        r#"test "$*" = "login status" || exit 2
if test ! -f "$HOME/refused"; then echo 'Logged in'; exit 0; fi
echo checked >> "$HOME/status-calls"
echo 'Not logged in' >&2
exit 1"#,
    );
    let out = lane.run(&[]);
    let err = text(&out).1;
    assert!(!out.status.success(), "{err}");
    assert_eq!(lane.sent("/starts").len(), 1, "{err}");
    assert_eq!(lane.sent("/claims").len(), 1);
    assert_eq!(lane.sent("/release")[0].json()["setup"], true);
    assert_eq!(err.matches("codex login --device-auth").count(), 1, "{err}");
    for file in ["gauge-calls", "status-calls"] {
        assert_eq!(
            std::fs::read_to_string(lane.op.path(file))
                .unwrap()
                .lines()
                .count(),
            1
        );
    }
}

#[test]
fn until_dry_skips_a_dead_profile_until_recovery_and_explains_switches() {
    let lane = Lane::new(&["card-1", "card-1", "card-2", "card-3"], EMPTY, false).harness(
        r#"cat >/dev/null
echo "${CLAUDE_CONFIG_DIR##*/}" >> "$HOME/ran"
if mkdir "$HOME/refused" 2>/dev/null; then
    echo '{"type":"result","is_error":true,"total_cost_usd":0,"api_error_status":null,"result":"Failed to authenticate: OAuth session expired and could not be refreshed"}'
    exit 1
fi
echo '{"ask":"Which one?"}' > .cm/result.json
if test "$(wc -l < "$HOME/ran")" -ge 3; then touch "$HOME/recovered"; fi"#,
    );
    let op = &lane.op;
    op.claude();
    std::fs::create_dir(op.path(".claude-second")).unwrap();
    let until = stamp(time::OffsetDateTime::now_utc() + time::Duration::hours(1));
    tool(
        &op.path("bin"),
        "claude",
        &format!(
            r#"
if test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-second"; then
    echo '{{"loggedIn":true,"loginExpiresAt":"{until}"}}'
elif test -d "$HOME/refused" && ! test -f "$HOME/recovered"; then
    echo unknown
else
    echo '{{"loggedIn":true}}'
fi"#
        ),
    );
    tool(
        &op.path("bin"),
        "codexbar",
        r#"
echo "${CLAUDE_CONFIG_DIR##*/}" >> "$HOME/gauge-calls"
if test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-testing" && test -d "$HOME/refused" && ! test -f "$HOME/recovered"; then exit 1; fi
echo '[{"usage":{"secondary":{"usedPercent":1}}}]'"#,
    );
    let out = lane.run(&["--cards", "4"]);
    let err = text(&out).1;
    assert!(out.status.success(), "{err}");
    assert_eq!(
        std::fs::read_to_string(op.path("gauge-calls"))
            .unwrap()
            .lines()
            .count(),
        3
    );
    {
        let file = "ran";
        assert_eq!(
            std::fs::read_to_string(op.path(file)).unwrap(),
            ".claude-testing\n.claude-second\n.claude-second\n.claude-testing\n",
            "{err}"
        );
    }
    for message in [
        "claude:testing signed out on",
        "claude:testing signed in again",
        "claude:second login expires at",
        "switched from claude:testing to claude:second because claude:testing signed out",
        "switched from claude:second to claude:testing",
    ] {
        assert_eq!(err.matches(message).count(), 1, "{err}");
    }
}

#[test]
fn until_dry_reports_usage_refusal_before_reusing_a_cached_reading() {
    let lane = Lane::new(&["card-1", "card-1"], EMPTY, false).harness(
        r#"cat >/dev/null
echo "${CLAUDE_CONFIG_DIR##*/}" >> "$HOME/ran"
if test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-testing"; then
    echo '{"type":"result","is_error":true,"api_error_status":429,"api_error":"usage_limit_reached","result":"Limit reached. Try later.","usage":{"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}'
    exit 1
fi
echo '{"ask":"Which one?"}' > .cm/result.json"#,
    );
    lane.op.claude();
    std::fs::create_dir(lane.op.path(".claude-second")).unwrap();
    tool(
        &lane.op.path("bin"),
        "codexbar",
        r#"echo '[{"usage":{"secondary":{"usedPercent":1}}}]'"#,
    );
    let out = lane.run(&["--cards", "2"]);
    let requests = lane.api.admissions();
    assert_eq!(requests.len(), 2, "{:?}", text(&out));
    let first = &requests[0].json()["logins"][0];
    let next = &requests[1].json()["logins"][0];
    assert!(first["refused_at"].is_null());
    assert!(next["refused_at"].is_number(), "{next}");
    assert_eq!(first["reading"], next["reading"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(lane.sent("/release").len(), 1);
    assert_eq!(
        std::fs::read_to_string(lane.op.path("ran")).unwrap(),
        ".claude-testing\n.claude-second\n"
    );
}

#[test]
fn waiting_for_dates_does_not_count_as_two_failed_workers() {
    let lane = Lane::new(&["a", "b"], EMPTY, false)
        .harness(r#"printf '{"until":{"after":"2030-01-01T00:00:00Z"},"note":"Try again"}' > .cm/result.json"#);
    let out = lane.run(&["--cards", "2"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        lines(&out)
            .iter()
            .filter(|s| s.contains("waiting,"))
            .count(),
        2
    );
    let releases = lane.sent("/release");
    assert_eq!(releases.len(), 2);
    for release in releases {
        assert_eq!(
            release.json()["until"],
            json!({"after":"2030-01-01T00:00:00Z"})
        );
    }
}
