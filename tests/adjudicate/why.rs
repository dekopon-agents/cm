//! Run both presentations of the same read. One GET per distinct resource on a stable read.

use super::*;
use std::collections::BTreeSet;

fn work(name: &str, lane: &str, waits: &[(&str, &str)]) -> Value {
    let mut card = work_view(name, vec![]);
    card["line"]["lane"] = json!(lane);
    card["line"]["waits_on"] = json!(
        waits
            .iter()
            .map(|(card, lane)| json!({"card":card,"lane":lane}))
            .collect::<Vec<_>>()
    );
    card["detail"]["submissions"] = json!(0);
    card
}

fn queue(lane: &str, cards: &[(&str, Value)]) -> Value {
    let rows = cards.iter().enumerate().map(|(i, (card, hold))| {
        let mut row = json!({"position": i+1, "card":card, "seat":{"band":"work","position":i+1},
            "claimable":hold.is_null()});
        if !hold.is_null() {
            row["hold"] = hold.clone();
        }
        row
    }).collect::<Vec<_>>();
    json!({"lane":lane,"cards":rows})
}

/// Start at the first view. Every part must appear in this order. The last one must end the output.
fn explain(views: Vec<Value>, queues: Vec<Value>, table: Option<&str>, parts: &[&str]) -> Value {
    explain_with(views, queues, table, parts, &[], Some(599))
}

fn explain_with(
    views: Vec<Value>,
    queues: Vec<Value>,
    table: Option<&str>,
    parts: &[&str],
    args: &[&str],
    poll: Option<u64>,
) -> Value {
    let start = views[0]["line"]["card"].as_str().unwrap().to_owned();
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            let mut health: Value = serde_json::from_str(common::HEALTH).unwrap();
            health["open"] = json!(["demo"]);
            if let Some(age) = poll {
                health["runner_polled_ago"] = json!(age);
            }
            return (200, health.to_string());
        }
        if common::board_read(req) {
            let mut board: Value = serde_json::from_str(&common::empty_board()).unwrap();
            board["cards"] = json!(views.iter().map(|v| &v["line"]).collect::<Vec<_>>());
            return (200, board.to_string());
        }
        let path = req.path.strip_prefix("/v1/epochs/demo/").unwrap();
        let reply = views
            .iter()
            .find(|v| path == format!("cards/{}", v["line"]["card"].as_str().unwrap()))
            .or_else(|| {
                queues
                    .iter()
                    .find(|q| path == format!("lanes/{}/queue", q["lane"].as_str().unwrap()))
            });
        match reply {
            Some(value) => (200, value.to_string()),
            None => (404, problem("no_such_card", path)),
        }
    });
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    if let Some(table) = table {
        let cm = dir.path().join("cm");
        std::fs::create_dir_all(&cm).unwrap();
        std::fs::write(cm.join("config.toml"), "lanes = 'custom.toml'").unwrap();
        std::fs::write(cm.join("custom.toml"), table).unwrap();
    }
    let run = |extra: &[&str]| {
        let before = api.requests().len();
        let out = cm_command()
            .env("CM_API", &api.url)
            .env("XDG_CONFIG_HOME", dir.path())
            .env("CM_TOKEN_DIR", dir.path())
            .args(["why", &start, "--epoch", "demo"])
            .args(args)
            .args(extra)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let mut seen = BTreeSet::new();
        for req in &api.requests()[before..] {
            assert_eq!(req.method, "GET");
            if req.path == "/health" {
                assert!(req.header("authorization").is_none());
            } else {
                assert_eq!(bearer(req)["scopes"], crate::common::scopes("read"));
            }
            assert!(seen.insert(req.path.clone()), "repeated {}", req.path);
        }
        out
    };
    let plain = text(&run(&[])).0;
    assert!(
        !plain.to_lowercase().contains("restart") && !plain.contains("cm work"),
        "{plain}"
    );
    let mut rest = plain.as_str();
    for part in parts {
        rest = rest
            .split_once(part)
            .unwrap_or_else(|| panic!("missing {part:?} in order:\n{plain}"))
            .1;
    }
    assert_eq!(rest, "\n", "{plain}");
    let data = json_of(&run(&["--json"]));
    let next = plain
        .lines()
        .filter_map(|r| r.strip_prefix("next: "))
        .collect::<Vec<_>>();
    assert_eq!(next, data["next"].as_str().into_iter().collect::<Vec<_>>());
    data
}

#[test]
fn dates_stay_visible_after_the_api_lifts_the_hold() {
    for met in [false, true] {
        let dates = json!([
            {"after":"1999-02-01T10:00:00Z","met":true},
            {"after":"1999-02-02T10:00:00Z","met":met}
        ]);
        let mut a = work("a", "build", &[]);
        a["line"]["outside"] = dates.clone();
        let hold = if met {
            Value::Null
        } else {
            json!({"kind":"outside"})
        };
        let mut q = queue("build", &[("a", hold)]);
        q["cards"][0]["outside"] = dates.clone();
        let parts = if met {
            &[
                "planned, claimable",
                "after 1999-02-01T10:00:00Z: met",
                "after 1999-02-02T10:00:00Z: met\nlocal plan:",
                "next: wait for the builder on a (build)",
            ][..]
        } else {
            &[
                "after 1999-02-01T10:00:00Z: met",
                "after 1999-02-02T10:00:00Z: unmet",
                "API checks dates at claim time",
                "operator with read and plan access",
                "re-pinning a with cm card repin",
                "next: wait until 1999-02-02T10:00:00Z for a",
            ][..]
        };
        let data = explain(vec![a], vec![q], None, parts);
        let step = &data["steps"][0];
        assert_eq!(step["outside"], dates);
        if met {
            assert!(step.get("date_advice").is_none());
            assert_eq!(step["queue"]["claimable"]["count"], 0);
        } else {
            assert_eq!(step["queue"]["held"]["kind"], "outside");
            let advice = step["date_advice"].as_str().unwrap();
            assert!(
                advice.contains("claim time") && advice.contains("re-pinning a with cm card repin")
            );
            assert!(data["demand"].is_null());
        }
    }
}

#[test]
fn a_builders_date_is_lifted_by_unparking() {
    for pinned in [false, true] {
        let mut q = queue("build", &[("a", json!({"kind":"outside"}))]);
        q["cards"][0]["outside"] = json!([
            {"after":"2030-01-01T00:00:00Z","met":!pinned},
            {"after":"2030-02-01T00:00:00Z","met":false,"claim":"c"}
        ]);
        let data = explain(
            vec![work("a", "build", &[])],
            vec![q],
            None,
            &["cm unpark a", "next: wait until 2030-02-01T00:00:00Z for a"],
        );
        let advice = data["steps"][0]["date_advice"].as_str().unwrap();
        assert_eq!(advice.contains("cm card repin"), pinned, "{advice}");
    }
}

#[test]
fn preflight_builder_dates_follow_the_claim_from_either_card() {
    let date = |claim: &str| json!({"after":"2030-02-01T00:00:00Z","met":false,"claim":claim});
    let file = json!({"after":"2030-01-01T00:00:00Z","met":false});
    let repin = "change dates in the card file by re-pinning patch with cm card repin";
    let lift = "lift the builder's wait with cm unpark patch";
    let advice = |action: &str| {
        format!(
            "The API checks dates at claim time. An operator with read and plan access can {action}."
        )
    };
    for (work_dates, pre_dates, expected) in [
        (json!([date("c")]), json!([date("c")]), advice(lift)),
        (
            json!([date("c")]),
            json!([file, date("other")]),
            advice(&format!("{repin} and {lift}~pre~2")),
        ),
        (
            json!([]),
            json!([date("c")]),
            "The API checks dates at claim time. To see which card owns the builder's wait, run cm card show --card patch.".to_owned(),
        ),
    ] {
        let (mut patch, mut pre) = preflight_for("patch", "patch~pre~2");
        let mut build = queue("build", &[("patch", json!({"kind":"preflight"}))]);
        let mut screen = queue("screen", &[("patch~pre~2", json!({"kind":"outside"}))]);
        patch["line"]["outside"] = work_dates.clone();
        build["cards"][0]["outside"] = work_dates.clone();
        pre["line"]["outside"] = pre_dates.clone();
        screen["cards"][0]["outside"] = pre_dates.clone();
        for direct in [false, true] {
            let mut views = vec![patch.clone(), pre.clone()];
            let mut parts = Vec::new();
            if direct {
                views.reverse();
            } else if work_dates != json!([]) {
                parts.extend(["after 2030-02-01T00:00:00Z: unmet", "cm unpark patch."]);
            }
            parts.extend([
                "preflight open",
                "after 2030-02-01T00:00:00Z: unmet",
                &expected,
                "next: wait until 2030-02-01T00:00:00Z for patch~pre~2",
            ]);
            let data = explain(views, vec![build.clone(), screen.clone()], None, &parts);
            let steps = data["steps"].as_array().unwrap();
            assert_eq!(steps.len(), if direct { 1 } else { 2 });
            if !direct && work_dates != json!([]) {
                assert_eq!(steps[0]["outside"], work_dates);
                assert_eq!(steps[0]["date_advice"], advice(lift));
            }
            let step = steps.last().unwrap();
            assert_eq!(step["outside"], pre_dates);
            assert_eq!(step["date_advice"], expected);
        }
    }
}

#[test]
fn a_dependency_and_its_preflight_can_each_own_a_date() {
    let (patch, pre) = preflight_for("patch", "pre");
    let mut build = queue(
        "build",
        &[
            ("a", json!({"kind":"waits","cards":["patch"]})),
            ("patch", json!({"kind":"preflight"})),
        ],
    );
    let mut screen = queue("screen", &[("pre", json!({"kind":"outside"}))]);
    let date = json!({"after":"2030-02-01T00:00:00Z","met":false,"claim":"c"});
    build["cards"][1]["outside"] = json!([date]);
    screen["cards"][0]["outside"] = json!([date,
        {"after":"2030-02-02T00:00:00Z","met":false,"claim":"other"}]);
    let data = explain(
        vec![work("a", "build", &[("patch", "build")]), patch, pre],
        vec![build, screen],
        None,
        &[
            "preflight open",
            "cm unpark patch and ",
            "cm unpark pre.",
            "next: wait until 2030-02-02T00:00:00Z for pre",
        ],
    );
    let advice = data["steps"][2]["date_advice"].as_str().unwrap();
    assert!(advice.contains("cm unpark patch") && advice.contains("cm unpark pre"));
}

#[test]
fn a_preflight_date_with_an_unreadable_subject_suggests_inspection() {
    let (_, mut pre) = preflight();
    let mut q = queue("screen", &[("pre", json!({"kind":"outside"}))]);
    let dates = json!([{"after":"2030-02-01T00:00:00Z","met":false,"claim":"c"}]);
    pre["line"]["outside"] = dates.clone();
    q["cards"][0]["outside"] = dates;
    let data = explain(
        vec![pre],
        vec![q],
        None,
        &["run cm card show --card a.\nnext: wait until 2030-02-01T00:00:00Z for pre"],
    );
    let advice = data["steps"][0]["date_advice"].as_str().unwrap();
    assert!(advice.contains("cm card show --card a") && !advice.contains("unpark"));
}

#[test]
fn release_and_live_holds_without_dates_give_no_date_advice() {
    for wait in release_waits("unknown").as_array().unwrap() {
        let mut q = queue("review", &[("a", json!({"kind":"outside"}))]);
        q["cards"][0]["outside"] = json!([wait]);
        let data = explain(
            vec![work("a", "review", &[])],
            vec![q],
            Some(TABLE),
            &[
                "a on review: planned, held",
                "unmet, answer unknown",
                "last read unknown",
                "unavailable",
                "next pass",
                "local plan: no later stages",
            ],
        );
        let step = &data["steps"][0];
        assert_eq!(step["outside"], json!([wait]));
        assert!(step.get("date_advice").is_none());
        assert!(data["next"].is_null());
    }
}

#[test]
fn only_dates_contribute_to_a_mixed_wait_along_a_dependency() {
    let waits = release_waits("no");
    let mixed = json!([
        {"after":"2032-05-10T00:00:00Z","met":false},
        waits[0],
        {"after":"2032-05-11T00:00:00Z","met":false}
    ]);
    let mut a = work("a", "build", &[("seed", "build")]);
    a["line"]["outside"] = json!([waits[1]]);
    let mut q = queue(
        "build",
        &[
            ("a", json!({"kind":"waits","cards":["seed"]})),
            ("seed", json!({"kind":"outside"})),
        ],
    );
    q["cards"][1]["outside"] = mixed.clone();
    let data = explain(
        vec![a, work("seed", "build", &[])],
        vec![q],
        None,
        &[
            "a on build: planned, waits on seed",
            "live app for seed at abc123",
            "saw 1.2.3",
            "  seed on build: planned, held: waiting for a date",
            "after 2032-05-10T00:00:00Z: unmet\n    after 2032-05-11T00:00:00Z: unmet",
            "re-pinning seed with cm card repin",
            "next: wait until 2032-05-11T00:00:00Z for seed",
        ],
    );
    assert_eq!(data["steps"][0]["outside"], json!([waits[1]]));
    assert!(data["steps"][0].get("date_advice").is_none());
    assert_eq!(data["steps"][1]["outside"], mixed);
}

#[test]
fn dates_along_a_dependency_chain_keep_the_person_as_the_next_action() {
    let first = json!([{"after":"2032-05-10T00:00:00Z","met":false}]);
    let second = json!([{"after":"2032-05-11T00:00:00Z","met":false}]);
    let mut a = work("a", "build", &[("seed", "build")]);
    a["line"]["outside"] = first.clone();
    let mut q = queue(
        "build",
        &[
            ("a", json!({"kind":"waits","cards":["seed"]})),
            ("seed", json!({"kind":"waits","cards":["choice"]})),
        ],
    );
    q["cards"][1]["outside"] = second.clone();
    let data = explain(
        vec![
            a,
            work("seed", "build", &[("choice", "disputes")]),
            work("choice", "disputes", &[]),
        ],
        vec![q, queue("disputes", &[("choice", Value::Null)])],
        None,
        &[
            "a on build: planned, waits on seed",
            "\n  after 2032-05-10T00:00:00Z: unmet",
            "re-pinning a with cm card repin",
            "\n  seed on build: planned, waits on choice",
            "\n    after 2032-05-11T00:00:00Z: unmet",
            "re-pinning seed with cm card repin",
            "\n    choice on disputes: planned, claimable",
            "next: wait for disputes on choice",
        ],
    );
    assert_eq!(data["steps"][0]["outside"], first);
    assert_eq!(data["steps"][0]["waits_on"], json!(["seed"]));
    assert_eq!(data["steps"][1]["outside"], second);
    assert_eq!(data["steps"][1]["waits_on"], json!(["choice"]));
    assert_eq!(data["steps"][2]["card"], "choice");
}

#[test]
fn a_preflight_waits_for_the_last_unmet_date_on_its_work_card() {
    let (a, mut pre) = preflight();
    pre["line"]["outside"] = json!([
        {"after":"2031-02-01T09:00:00.500Z","met":false},
        {"after":"2031-02-01T09:00:00Z","met":false}
    ]);
    let data = explain(
        vec![a, pre],
        vec![
            queue("build", &[("a", json!({"kind":"preflight"}))]),
            queue("screen", &[("pre", json!({"kind":"outside"}))]),
        ],
        None,
        &[
            "pre on screen: planned, preflight open",
            "after 2031-02-01T09:00:00.500Z: unmet",
            "after 2031-02-01T09:00:00Z: unmet",
            "re-pinning a with cm card repin",
            "next: wait until 2031-02-01T09:00:00.500Z for pre",
        ],
    );
    assert!(
        data["steps"][1]["date_advice"]
            .as_str()
            .unwrap()
            .contains("re-pinning a with cm card repin")
    );
}

#[test]
fn absent_and_empty_dates_keep_the_same_explanation() {
    let mut a = work("a", "build", &[]);
    let mut q = queue("build", &[("a", Value::Null)]);
    let parts = &[
        "a on build: planned, claimable\nlocal plan:",
        "next: wait for the builder on a (build)",
    ];
    let absent = explain(vec![a.clone()], vec![q.clone()], Some(TABLE), parts);
    a["line"]["outside"] = json!([]);
    q["cards"][0]["outside"] = json!([]);
    let empty = explain(vec![a], vec![q], Some(TABLE), parts);
    assert_eq!(absent, empty);
    assert!(empty["steps"][0].get("outside").is_none());
    assert!(empty["steps"][0].get("date_advice").is_none());
}

#[test]
fn a_date_passing_between_reads_retries_before_giving_advice() {
    let mut a = work("a", "build", &[]);
    a["line"]["outside"] = json!([{"after":"2032-05-10T00:00:00Z","met":false}]);
    let mut q = queue("build", &[("a", Value::Null)]);
    q["cards"][0]["outside"] = json!([{"after":"2032-05-10T00:00:00Z","met":true}]);
    let api = changing_api(vec![a.clone(), a], vec![q.clone(), q]);
    assert_eq!(read_once(&api), json!({"changing":"a","next":null}));
    assert_eq!(api.requests().len(), 4);
}

fn retry_claimable(first: Value, second: Value, q: Value) -> (String, Value) {
    let run = |args: &[&str]| {
        let api = changing_api(
            vec![first.clone(), second.clone()],
            vec![q.clone(), q.clone()],
        );
        let out = run_why(&api, cm_command(), args);
        assert!(out.status.success(), "{:?}", text(&out));
        let requests = api.requests();
        for path in [
            "/v1/epochs/demo/cards/a",
            "/v1/epochs/demo/lanes/build/queue",
        ] {
            assert_eq!(
                requests.iter().filter(|r| r.path == path).count(),
                2,
                "{path}: {}",
                text(&out).0
            );
        }
        out
    };
    (text(&run(&[])).0, json_of(&run(&["--json"])))
}

#[test]
fn a_lifted_date_retries_before_reporting_claimable() {
    let clear = work("a", "build", &[]);
    let mut waiting = clear.clone();
    waiting["line"]["outside"] = json!([{"after":"2032-05-10T00:00:00Z","met":false}]);
    let mut q = queue("build", &[("a", Value::Null)]);
    for empty in [false, true] {
        if empty {
            q["cards"][0]["outside"] = json!([]);
        }
        let (plain, data) = retry_claimable(waiting.clone(), clear.clone(), q.clone());
        assert!(plain.contains("planned, claimable\nlocal plan:"), "{plain}");
        assert!(plain.ends_with("next: wait for the builder on a (build)\n"));
        let step = &data["steps"][0];
        assert_eq!(step["queue"]["claimable"]["count"], 0);
        assert!(step.get("outside").is_none());
        assert!(step.get("date_advice").is_none());
        assert_eq!(data["next"], "wait for the builder on a (build)");
    }
}

#[test]
fn a_claimable_card_with_a_persistent_unmet_wait_is_changing() {
    let waits = release_waits("no");
    for wait in [
        json!({"after":"2032-05-10T00:00:00Z","met":false}),
        waits[0].clone(),
        waits[1].clone(),
    ] {
        let mut a = work("a", "build", &[]);
        a["line"]["outside"] = json!([wait]);
        let (plain, data) = retry_claimable(a.clone(), a, queue("build", &[("a", Value::Null)]));
        assert_eq!(plain, "a is changing. No next action.\n");
        assert_eq!(data, json!({"changing":"a","next":null}));
    }
}

#[test]
fn a_met_date_on_only_the_claimable_card_needs_no_retry() {
    let mut a = work("a", "build", &[]);
    let dates = json!([{"after":"2032-05-10T00:00:00Z","met":true}]);
    a["line"]["outside"] = dates.clone();
    let data = explain(
        vec![a],
        vec![queue("build", &[("a", Value::Null)])],
        None,
        &[
            "planned, claimable\n  after 2032-05-10T00:00:00Z: met\nlocal plan:",
            "next: wait for the builder on a (build)",
        ],
    );
    assert_eq!(data["steps"][0]["outside"], dates);
    assert!(data["steps"][0].get("date_advice").is_none());
}

#[test]
fn behind_only_claimable_cards() {
    let data = explain(
        vec![
            work("a", "build", &[]),
            work("b", "build", &[]),
            work("c", "build", &[]),
        ],
        vec![queue(
            "build",
            &[
                ("b", Value::Null),
                ("held", json!({"kind":"leased"})),
                ("c", Value::Null),
                ("a", Value::Null),
                ("last", Value::Null),
            ],
        )],
        None,
        &[
            "a on build: planned",
            "2 claimable ahead\n  - b\n  - c",
            "local plan: later stages unknown",
            "next: cm card first --card a --dry-run --epoch demo",
        ],
    );
    assert_eq!(
        data["steps"][0]["queue"]["claimable"],
        json!({"count":2,"ahead":["b","c"]})
    );
}

#[test]
fn preview_keeps_the_entire_queue_in_json() {
    let mut a = work("a", "build", &[("a~pre~1", "screen")]);
    a["detail"]["role"]["preflight"] = json!("a~pre~1");
    let (_, mut pre) = preflight();
    pre["line"]["card"] = json!("a~pre~1");
    let cards = ["one", "two", "three", "four", "five", "a~pre~1"].map(|name| (name, Value::Null));
    let data = explain(
        vec![a, pre],
        vec![
            queue("build", &[("a", json!({"kind":"preflight"}))]),
            queue("screen", &cards),
        ],
        None,
        &[
            "waits on ~pre~1",
            "\n  ~pre~1 on screen: planned, preflight open, 5 claimable ahead\n    - one\n    - two\n    - three\n    ... and 2 more\nlocal plan:",
            "next: wait for the reader on a~pre~1 (screen)",
        ],
    );
    let step = &data["steps"][1];
    assert_eq!(step["card"], "a~pre~1");
    assert_eq!(
        step["queue"]["claimable"],
        json!({"count":5,"ahead":["one","two","three","four","five"]})
    );
}

fn preflight() -> (Value, Value) {
    preflight_for("a", "pre")
}

fn preflight_for(subject: &str, name: &str) -> (Value, Value) {
    let mut a = work(subject, "build", &[(name, "screen")]);
    a["detail"]["role"]["preflight"] = json!(name);
    let mut pre = gate_on(name, subject, vec![]);
    pre["line"]["lane"] = json!("screen");
    pre["line"]["state"] = json!("planned");
    pre["detail"]["role"] = json!({"kind":"preflight","pin":1});
    (a, pre)
}

#[test]
fn waiting_preflight_shows_the_promise_of_the_work_and_its_review() {
    let (mut a, mut pre) = preflight();
    a["detail"]["role"]["promise"] = json!("design");
    pre["line"]["promise"] = json!("design");
    let data = explain(
        vec![a, pre],
        vec![
            queue("build", &[("a", json!({"kind":"preflight"}))]),
            queue("screen", &[("other", Value::Null), ("pre", Value::Null)]),
        ],
        None,
        &[
            "kind=design, held: preflight",
            "\n  pre on screen: planned, kind=design, preflight open",
            "1 claimable ahead\n    - other",
            "next: wait for the reader on pre (screen)",
        ],
    );
    assert_eq!(data["demand"]["seconds_ago"], 599);
    assert_eq!(data["steps"][0]["promise"], "design");
    assert_eq!(data["steps"][1]["promise"], "design");
    assert_eq!(data["steps"][1]["kind"], "preflight");
    assert_eq!(
        data["steps"][1]["queue"]["claimable"]["ahead"],
        json!(["other"])
    );
}

#[test]
fn a_live_preflight_conflicts_with_a_table_without_one() {
    let (a, pre) = preflight();
    let data = explain(
        vec![a, pre],
        vec![
            queue("build", &[("a", json!({"kind":"preflight"}))]),
            queue("screen", &[("pre", Value::Null)]),
        ],
        Some(TABLE),
        &[
            "preflight open",
            "local plan: later stages unknown (preflight conflicts with screen)",
            "next: wait for the reader on pre (screen)",
        ],
    );
    assert_eq!(
        data["local_plan"],
        json!({"unknown":"preflight conflicts with screen"})
    );
}

fn after_move(after: &str, plan: &str) -> Value {
    let (mut a, mut pre) = preflight();
    a["line"]["lane"] = json!("draft");
    a["line"]["waits_on"] = json!([]);
    a["detail"]["edits"] = json!(1);
    a["detail"]["role"]["moves"] = json!(1);
    a["history"] = json!([{"seq":2,"at":90,"actor":"plan","verb":"edit","opened":[],
        "event":{"verb":"edit","card":"a","edits":0,"reason":"transfer",
            "change":{"kind":"lane","lane":"draft"}},
        "receipt":{"kind":"edited","card":"a"}}]);
    pre["line"]["state"] = json!("cancelled");
    pre["detail"]["standing"] = json!({"kind":"cancelled"});
    let table = TABLE.replacen("preflight = false", "preflight = \"screen\"", 1);
    let table = format!(
        r#"{table}
[[lanes]]
worker = "person"
kit = false
lane = {{ name = "draft", asks = 0, preflight = false, after = {after}, adopts = false }}
"#
    );
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lanes.toml");
    std::fs::write(&file, table).unwrap();
    let data = explain_with(
        vec![a, pre],
        vec![queue("draft", &[("a", Value::Null)])],
        None,
        &[
            "a on draft: planned, claimable",
            "pre on screen: cancelled, preflight closed",
            &format!("local plan: {plan}\n"),
            "next: wait for the builder on a (draft)",
        ],
        &["--lanes", file.to_str().unwrap()],
        Some(0),
    );
    assert_eq!(data["steps"][1]["card"], "pre");
    assert_eq!(data["steps"][1]["state"], "cancelled");
    assert_eq!(data["steps"][1]["kind"], "preflight");
    data["local_plan"].clone()
}

#[test]
fn a_move_cancels_preflight_and_keeps_the_destination_review() {
    let plan = after_move(
        r#"[[{ name = "peer", lane = "review" }]]"#,
        "peer on review",
    );
    assert_eq!(
        plan,
        json!({"later_stages":[[{"name":"peer","lane":"review"}]]})
    );
}

#[test]
fn a_move_cancels_preflight_with_no_later_stages() {
    assert_eq!(
        after_move("[]", "no later stages"),
        json!({"later_stages":[]})
    );
}

#[test]
fn demand_reads_are_facts_not_runner_status() {
    for (age, description, expected) in [
        (Some(2), "demand last read 2s ago", json!({"seconds_ago":2})),
        (
            Some(3000),
            "demand last read 50m ago",
            json!({"seconds_ago":3000}),
        ),
        (None, "no demand read since API startup", json!("never")),
    ] {
        let (a, pre) = preflight();
        let data = explain_with(
            vec![a, pre],
            vec![
                queue("build", &[("a", json!({"kind":"preflight"}))]),
                queue("screen", &[("other", Value::Null), ("pre", Value::Null)]),
            ],
            None,
            &[
                "1 claimable ahead",
                description,
                "The operator knows whether the loop is stopped.",
                "next: wait for the reader on pre (screen)",
            ],
            &[],
            age,
        );
        assert_eq!(data["demand"], expected);
    }
}

#[test]
fn two_deep() {
    let data = explain(
        vec![
            work("a", "build", &[("b", "build")]),
            work("b", "build", &[("c", "disputes")]),
            work("c", "disputes", &[]),
        ],
        vec![
            queue(
                "build",
                &[
                    ("a", json!({"kind":"waits","cards":["b"]})),
                    ("b", json!({"kind":"waits","cards":["c"]})),
                ],
            ),
            queue("disputes", &[("c", Value::Null)]),
        ],
        None,
        &[
            "a on build: planned, waits on b",
            "\n  b on build: planned, waits on c",
            "\n    c on disputes: planned",
            "next: wait for disputes on c",
        ],
    );
    let steps = data["steps"].as_array().unwrap();
    assert!(data["demand"].is_null());
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[1]["queue"]["held"]["cards"], json!(["c"]));
    assert_eq!(steps[2]["for_card"], "b");
    assert_eq!(steps[2]["lane"], "disputes");
    assert_eq!(steps[2]["state"], "planned");
}

#[test]
fn a_free_dependency_waits_for_its_builder() {
    let mut busy = work("busy", "test", &[]);
    busy["line"]["state"] = json!("working");
    busy["detail"]["standing"] =
        json!({"kind":"working","generation":1,"cut":false,"launch":"one"});
    let data = explain(
        vec![
            work("a", "build", &[("busy", "test"), ("free", "review")]),
            busy,
            work("free", "review", &[]),
        ],
        vec![
            queue(
                "build",
                &[("a", json!({"kind":"waits","cards":["busy","free"]}))],
            ),
            queue("test", &[("busy", json!({"kind":"leased"}))]),
            queue("review", &[("free", Value::Null)]),
        ],
        Some(TABLE),
        &[
            "busy on test: working, held: leased",
            "free on review: planned",
            "local plan: check on ci",
            "next: wait for the builder on free (review)",
        ],
    );
    assert_eq!(data["steps"][1]["state"], "working");
    assert_eq!(data["steps"][2]["for_card"], "a");
}

const TABLE: &str = r#"
[files]
"template/frame" = "frame.md"
[[lanes]]
worker = "person"
kit = false
lane = { name = "BUILD", asks = 0, preflight = false, adopts = false, after = [
  [{ name = "check", lane = "ci" }],
  [{ name = "peer", lane = "review" }, { name = "review", lane = "review" }],
  [{ name = "audit", lane = "audit" }],
  [{ name = "land", lane = "ship" }]
] }
[[lanes]]
worker = "model"
kit = { harness = "codex", model = "model-a", effort = "high", recipe = { template = "frame", rules = [], skills = [] } }
limits = { capacity = 1, lease = 3600, attempts = 3 }
lane = { name = "review", asks = 2, preflight = false, after = [], adopts = false }
"#;

#[test]
fn explicit_lanes_override_config_without_advising_manual_work() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("local plan.toml");
    std::fs::write(&file, TABLE).unwrap();
    let path = file.to_str().unwrap();
    let data = explain_with(
        vec![work("a", "review", &[])],
        vec![queue("review", &[("a", Value::Null)])],
        Some("invalid"),
        &[
            "local plan: no later stages",
            "next: wait for the builder on a (review)",
        ],
        &["--lanes", path],
        Some(0),
    );
    assert_eq!(data["local_plan"]["later_stages"], json!([]));
}

fn review(table: Option<&str>, end: &[&str]) -> Value {
    review_after(
        table,
        end,
        submitted(20, "a", 2, &["check"]),
        verdict(21, "check", "accept", "green", &["pending", "accepted"]),
    )
}

fn review_after(table: Option<&str>, end: &[&str], submit: Value, opened: Value) -> Value {
    let mut a = work("a", "build", &[("pending", "review")]);
    a["history"] = json!([submitted(10, "a", 1, &["old"]), submit]);
    a["detail"]["submissions"] = json!(2);
    a["detail"]["standing"] = json!({"kind":"submitted","stage":1,"submission":{"adopts":[]}});
    a["line"]["state"] = json!("submitted");
    let mut check = gate_view("check", 2, opened.clone());
    if opened["verb"] == "force" {
        check["detail"]["standing"] = opened["receipt"]["state"].clone();
    }
    check["line"]["lane"] = json!("ci");
    check["detail"]["role"]["gate"] = json!("check");
    let mut accepted = gate_view(
        "accepted",
        2,
        verdict(22, "accepted", "accept", "looks good", &[]),
    );
    accepted["detail"]["role"]["stage"] = json!(1);
    let mut pending = gate_on("pending", "a", vec![opened]);
    pending["line"]["state"] = json!("planned");
    pending["detail"]["role"]["gate"] = json!("peer");
    pending["detail"]["role"]["submission"] = json!(2);
    pending["detail"]["role"]["stage"] = json!(1);
    let mut parts = vec![
        "a on build: submitted",
        "check on ci: shipped, submission 2 stage 1 check accepted",
        "accepted on review: shipped, submission 2 stage 2 accepted",
        "pending on review: planned, submission 2 stage 2 peer open",
    ];
    parts.extend_from_slice(end);
    let data = explain(
        vec![a, check, accepted, pending],
        vec![
            queue("build", &[("a", json!({"kind":"submitted"}))]),
            queue("review", &[("pending", Value::Null)]),
        ],
        table,
        &parts,
    );
    let steps = data["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 4);
    assert_eq!(steps[1]["stage"], 1);
    assert_eq!(steps[2]["submission"], 2);
    assert_eq!(steps[2]["verdict"], "accept");
    assert_eq!(steps[3]["name"], "peer");
    assert_eq!(steps[3]["verdict"], Value::Null);
    data
}

const REPEAT_TABLE: &str = r#"
[files]
[[lanes]]
worker = "person"
kit = false
lane = { name = "build", asks = 0, preflight = "screen", adopts = false, after = [
  [{ name = "review", lane = "review" }, { name = "peer", lane = "reader", again = "if-it-refused" }],
  [{ name = "ship", lane = "ship" }]
] }
"#;

fn ship_after_review(skip: Option<u32>) -> (Vec<Value>, Vec<Value>) {
    let (mut a, mut pre) = preflight();
    pre["line"]["state"] = json!("shipped");
    pre["detail"]["standing"] = json!({"kind":"judged","verdict":"accept"});
    a["line"]["waits_on"] = json!([{"card":"a~ship~1","lane":"ship"}]);
    a["line"]["state"] = json!("submitted");
    a["detail"]["submissions"] = json!(2);
    a["detail"]["standing"] = json!({"kind":"submitted","stage":1,"submission":{"adopts":[]}});
    a["history"] = json!([
        submitted(10, "a", 1, &["a~peer~1", "a~review~1"]),
        submitted(20, "a", 2, &["a~review~2"])
    ]);
    if let Some(submission) = skip {
        a["detail"]["role"]["skipped_reviews"] =
            json!([{"gate":"peer","submission":submission,"accepted":1}]);
    }
    let mut peer = gate_view("a~peer~1", 1, verdict(11, "a~peer~1", "accept", "ok", &[]));
    peer["line"]["lane"] = json!("reader");
    peer["detail"]["role"]["gate"] = json!("peer");
    let fix = gate_view(
        "a~review~1",
        1,
        verdict(12, "a~review~1", "fix", "add a test", &[]),
    );
    let opened = verdict(21, "a~review~2", "accept", "covered", &["a~ship~1"]);
    let review = gate_view("a~review~2", 2, opened.clone());
    let mut ship = gate_on("a~ship~1", "a", vec![opened]);
    ship["line"]["state"] = json!("planned");
    ship["line"]["lane"] = json!("ship");
    ship["detail"]["role"]["gate"] = json!("ship");
    ship["detail"]["role"]["stage"] = json!(1);
    ship["detail"]["role"]["submission"] = json!(2);
    (
        vec![a, pre, peer, fix, review, ship],
        vec![
            queue("build", &[("a", json!({"kind":"submitted"}))]),
            queue("ship", &[("a~ship~1", Value::Null)]),
        ],
    )
}

#[test]
fn kept_review_counts_only_for_its_submission_and_preserves_lane_checks() {
    let conflict = REPEAT_TABLE.replace("lane = \"review\"", "lane = \"other\"");
    let renamed = REPEAT_TABLE.replace("name = \"peer\"", "name = \"other\"");
    let still_open = REPEAT_TABLE
        .replace("}, { name = \"peer\"", "}], [{ name = \"peer\"")
        .replace("}],\n  [{ name = \"ship\"", "}, { name = \"ship\"");
    let unknown = "gate stages conflict with the card or are incomplete";
    for (skip, table, matches) in [
        (Some(2), REPEAT_TABLE, true),
        (None, REPEAT_TABLE, false),
        (Some(3), REPEAT_TABLE, false),
        (Some(2), conflict.as_str(), false),
        (Some(2), renamed.as_str(), false),
        (Some(2), still_open.as_str(), false),
    ] {
        let (views, queues) = ship_after_review(skip);
        let kept = if skip == Some(2) {
            "  peer approval kept from submission 1 for submission 2\n"
        } else {
            ""
        };
        let parts: &[&str] = &[
            &format!(
                "a on build: submitted, waits on ~ship~1\n{kept}  pre on screen: shipped, preflight accepted"
            ),
            "~review~2 on review: shipped, submission 2 stage 1 accepted",
            "~ship~1 on ship: planned, submission 2 stage 2 open",
            if matches {
                "local plan: no later stages"
            } else {
                "local plan: later stages unknown"
            },
            "next: wait for the script on a~ship~1 (ship)",
        ];
        let data = explain(views, queues, Some(table), parts);
        let steps = data["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        assert_eq!(steps[0]["waits_on"], json!(["a~ship~1"]));
        if skip == Some(2) {
            assert_eq!(
                steps[0]["skipped_reviews"],
                json!([{"gate":"peer","submission":2,"accepted":1}])
            );
        } else {
            assert!(steps[0].get("skipped_reviews").is_none());
        }
        assert_eq!(steps[2]["name"], "review");
        assert_eq!(steps[2]["submission"], 2);
        assert_eq!(steps[2]["verdict"], "accept");
        assert_eq!(steps[3]["name"], "ship");
        assert_eq!(steps[3]["queue"]["claimable"]["count"], 0);
        if matches {
            assert_eq!(data["local_plan"], json!({"later_stages":[]}));
        } else {
            assert_eq!(data["local_plan"], json!({"unknown":unknown}));
        }
    }
}

#[test]
fn kept_review_stays_with_the_dependency_that_earned_it() {
    let (mut views, mut queues) = ship_after_review(Some(2));
    views.insert(0, work("b", "build", &[("a", "build")]));
    queues[0] = queue(
        "build",
        &[
            ("b", json!({"kind":"waits","cards":["a"]})),
            ("a", json!({"kind":"submitted"})),
        ],
    );
    let data = explain(
        views,
        queues,
        Some(TABLE),
        &[
            "b on build: planned, waits on a",
            "  a on build: submitted, waits on ~ship~1\n    peer approval kept from submission 1 for submission 2",
            "local plan: check on ci",
            "next: wait for the script on a~ship~1 (ship)",
        ],
    );
    assert!(data["steps"][0].get("skipped_reviews").is_none());
    assert_eq!(
        data["steps"][1]["skipped_reviews"],
        json!([{"gate":"peer","submission":2,"accepted":1}])
    );
    assert_eq!(
        data["local_plan"]["later_stages"][0],
        json!([{"name":"check","lane":"ci"}])
    );
}

#[test]
fn study_and_eval_wait_for_researchers() {
    for lane in ["study", "EvAl"] {
        explain(
            vec![work("a", lane, &[])],
            vec![queue(lane, &[("a", Value::Null)])],
            None,
            &[&format!("next: wait for the researcher on a ({lane})")],
        );
    }
}

#[test]
fn current_review() {
    let data = review(
        Some(TABLE),
        &[
            "local plan: audit -> land on ship",
            "next: wait for the reader on pending (review)",
        ],
    );
    assert_eq!(
        data["local_plan"]["later_stages"],
        json!([
        [{"name":"audit","lane":"audit"}],[{"name":"land","lane":"ship"}]])
    );
}

#[test]
fn missing_or_conflicting_plan() {
    let conflict = TABLE.replace("lane = \"ci\"", "lane = \"other\"");
    for table in [None, Some(conflict.as_str()), Some("lanes = [")] {
        let data = review(
            table,
            &[
                "local plan: later stages unknown",
                "next: wait for the reader on pending (review)",
            ],
        );
        assert!(data["local_plan"]["unknown"].is_string());
        assert!(data["local_plan"].get("later_stages").is_none());
    }
}

#[test]
fn refused() {
    let (mut a, mut pre) = preflight();
    a["line"]["waits_on"] = json!([{"card":"decision","lane":"disputes"}]);
    pre["line"]["state"] = json!("shipped");
    pre["detail"]["standing"] = json!({"kind":"judged","verdict":"fix"});
    let mut bug = bug_on("decision", "a", vec![]);
    bug["detail"]["role"]["why"] = json!("refusal");
    let data = explain(
        vec![a, pre, bug],
        vec![
            queue(
                "build",
                &[("a", json!({"kind":"waits","cards":["decision"]}))],
            ),
            queue("disputes", &[("decision", Value::Null)]),
        ],
        None,
        &[
            "waits on decision",
            "preflight refused (fix)",
            "decision on disputes: planned, bug (refusal)",
            "next: cm moves --card decision --epoch demo",
        ],
    );
    assert_eq!(data["steps"][2]["why"], "refusal");
    assert_eq!(data["steps"][1]["verdict"], "fix");
}

#[test]
fn lane_and_counter_holds() {
    for (hold, reason, next) in [
        (
            json!({"kind":"full"}),
            "full",
            "wait for a builder to free a slot on build",
        ),
        (
            json!({"kind":"capped","counter":"rounds"}),
            "capped on rounds",
            "wait for disputes on a",
        ),
        (
            json!({"kind":"capped","counter":"attempts"}),
            "capped on attempts",
            "wait for a decision on a",
        ),
    ] {
        let data = explain(
            vec![work("a", "build", &[])],
            vec![queue("build", &[("a", hold.clone())])],
            None,
            &["a on build: planned, held: ", reason, "next: ", next],
        );
        assert_eq!(data["steps"][0]["queue"]["held"], hold);
    }
}

#[test]
fn finished() {
    for (state, standing) in [
        ("shipped", json!({"kind":"done","submission":{"adopts":[]}})),
        ("cancelled", json!({"kind":"cancelled"})),
    ] {
        let mut a = work("a", "build", &[]);
        a["line"]["state"] = json!(state);
        a["detail"]["standing"] = standing;
        let data = explain(vec![a], vec![], Some(TABLE), &["a on build: ", state]);
        assert_eq!(data["steps"][0]["state"], state);
        assert!(data["local_plan"].is_null());
        assert!(data["next"].is_null());
    }
}

fn forced(card: &str, form: Value, state: Value, opened: &[&str]) -> Value {
    json!({"seq":21,"at":121,"actor":"admin","verb":"force",
       "event":{"verb":"force","card":card,"reason":"approved","form":form},
       "receipt":{"kind":"forced","card":card,"generation":1,
           "counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},"state":state},
       "opened":opened})
}

#[test]
fn a_continue_opens_the_current_submission() {
    let again = forced(
        "a",
        json!({"kind":"continue","adopts":[]}),
        json!({"kind":"submitted","stage":0,"submission":{"adopts":[]}}),
        &["check"],
    );
    review_after(
        None,
        &["next: wait for the reader on pending (review)"],
        again,
        verdict(22, "check", "accept", "green", &["pending", "accepted"]),
    );
}

#[test]
fn a_forced_ship_accepts_and_opens_the_next_reviews() {
    let ship = forced(
        "check",
        json!({"kind":"ship","verdict":"accept"}),
        json!({"kind":"forced","submission":{"adopts":[]}}),
        &["pending", "accepted"],
    );
    review_after(
        Some(TABLE),
        &[
            "local plan: audit -> land on ship",
            "next: wait for the reader on pending (review)",
        ],
        submitted(20, "a", 2, &["check"]),
        ship,
    );
}

#[test]
fn a_shared_dependency_is_named_twice_but_expanded_once() {
    let data = explain(
        vec![
            work("a", "build", &[("b", "build"), ("c", "build")]),
            work("b", "build", &[("d", "test")]),
            work("c", "build", &[("d", "test")]),
            work("d", "test", &[("e", "disputes")]),
            work("e", "disputes", &[]),
        ],
        vec![
            queue(
                "build",
                &[
                    ("a", json!({"kind":"waits","cards":["b","c"]})),
                    ("b", json!({"kind":"waits","cards":["d"]})),
                    ("c", json!({"kind":"waits","cards":["d"]})),
                ],
            ),
            queue("test", &[("d", json!({"kind":"waits","cards":["e"]}))]),
            queue("disputes", &[("e", Value::Null)]),
        ],
        None,
        &[
            "a on build: planned, waits on b c",
            "\n  b on build: planned, waits on d",
            "\n    d on test: planned, waits on e",
            "\n      e on disputes: planned",
            "\n  c on build: planned, waits on d",
            "next: wait for disputes on e",
        ],
    );
    assert_eq!(data["steps"].as_array().unwrap().len(), 5);
    assert_eq!(data["steps"][4]["waits_on"], json!(["d"]));
}

#[test]
fn merge_leaves_later_gates_unknown() {
    let (mut a, mut pre) = preflight();
    a["line"]["lane"] = json!("merge");
    a["line"]["waits_on"] = json!([]);
    pre["line"]["state"] = json!("shipped");
    pre["detail"]["standing"] = json!({"kind":"judged","verdict":"accept"});
    pre["line"]["waits_on"] = json!([{"card":"later","lane":"review"}]);
    let data = explain(
        vec![a, pre],
        vec![queue("merge", &[("a", Value::Null)])],
        Some(&TABLE.replace("name = \"review\"", "name = \"merge\"")),
        &[
            "preflight accepted",
            "local plan: later stages unknown",
            "a merge's later gates aren't worked out here",
            "next: wait for the builder on a (merge)",
        ],
    );
    assert_eq!(data["steps"][1]["waits_on"], json!([]));
    assert!(
        !data["local_plan"]["unknown"]
            .as_str()
            .unwrap()
            .contains("conflict")
    );
}

#[test]
fn a_required_preflight_needs_a_card_or_a_covering_check() {
    let table = TABLE.replacen("preflight = false", "preflight = \"screen\"", 1);
    let mut a = work("a", "build", &[]);
    let q = queue("build", &[("a", Value::Null)]);
    let data = explain(
        vec![a.clone()],
        vec![q.clone()],
        Some(&table),
        &[
            "local plan: later stages unknown",
            "requires preflight on screen",
            "next: wait for the builder on a (build)",
        ],
    );
    assert!(data["local_plan"]["unknown"].is_string());
    a["history"] = json!([{"seq":2,"at":90,"actor":"plan","verb":"create","opened":["a"],
        "receipt":{"kind":"created","card":"a"},
        "event":{"verb":"create","lane":"build","file":a["detail"]["role"]["file"],
         "checked":{"base":"abc","check":"draft","findings":[]}}}]);
    explain(
        vec![a],
        vec![q],
        Some(&table),
        &[
            "local plan: check on ci",
            "next: wait for the builder on a (build)",
        ],
    );
}

fn working(cut: bool) -> Value {
    let mut a = work("a", "build", &[]);
    a["line"]["state"] = json!("working");
    a["detail"]["standing"] = json!({"kind":"working","generation":1,"cut":cut,"launch":"first","lease_until":4102444800u64});
    a
}

#[test]
fn last_attempt_skips_the_lapsed_card() {
    let data = explain(
        vec![working(true)],
        vec![queue("build", &[("a", json!({"kind":"last_attempt"}))])],
        None,
        &[
            "working",
            "next: the next claim files a cap bug and skips a",
        ],
    );
    assert_eq!(data["steps"][0]["queue"]["held"]["kind"], "last_attempt");
}

#[test]
fn gates_ahead_are_not_passable_work() {
    let mut q = queue("build", &[("gate", Value::Null), ("a", Value::Null)]);
    q["cards"][0]["seat"]["band"] = json!("gate");
    explain(
        vec![work("a", "build", &[])],
        vec![q],
        None,
        &[
            "1 claimable ahead",
            "next: wait for the builder on a (build)",
        ],
    );
}

#[test]
fn a_decision_beats_an_agent_wait_but_a_hand_filing_does_not() {
    for (why, next) in [
        ("ask", "cm moves --card bug --epoch demo"),
        ("hand", "wait for the builder on busy (test)"),
    ] {
        let mut bug = bug_on("bug", "a", vec![]);
        bug["detail"]["role"]["why"] = json!(why);
        explain_with(
            vec![
                work("a", "build", &[("busy", "test"), ("bug", "disputes")]),
                work("busy", "test", &[]),
                bug,
            ],
            vec![
                queue(
                    "build",
                    &[("a", json!({"kind":"waits","cards":["busy","bug"]}))],
                ),
                queue("test", &[("busy", Value::Null)]),
                queue("disputes", &[("bug", Value::Null)]),
            ],
            None,
            &[&format!("next: {next}")],
            &[],
            Some(3600),
        );
    }
}

/// A changing response or failed health call needs a stand-in that counts each read.
fn changing_api(cards: Vec<Value>, queues: Vec<Value>) -> StandIn {
    StandIn::start(move |req, n| {
        assert_eq!(req.method, "GET");
        let answer = match req.path.as_str() {
            "/v1/epochs/demo/cards/a" => cards.get(n / 2),
            "/v1/epochs/demo/lanes/build/queue" => queues.get(n / 2),
            "/health" if cards.len() > 1 => return (200, common::HEALTH.into()),
            "/health" => return (503, problem("unavailable", "busy")),
            _ => None,
        };
        match answer {
            Some(value) => (200, value.to_string()),
            None => (404, problem("no_such_card", "unexpected read")),
        }
    })
}

fn read_once(api: &StandIn) -> Value {
    read_with(api, cm_command())
}

fn read_with(api: &StandIn, command: std::process::Command) -> Value {
    json_of(&run_why(api, command, &["--json"]))
}

fn run_why(api: &StandIn, mut command: std::process::Command, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    command
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", dir.path())
        .env("XDG_CONFIG_HOME", dir.path())
        .args(["why", "a", "--epoch", "demo"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn the_health_deadline_marks_unfinished_requests_and_bodies_as_errors() {
    use common::telemetry::{api_span, attribute, collector, spans};
    for (body_only, reason) in [(false, "request"), (true, "read response body")] {
        let api = StandIn::start(|req, _| match req.path.as_str() {
            "/health" => (200, common::HEALTH.to_owned()),
            "/v1/epochs/demo/cards/a" => (200, work("a", "build", &[]).to_string()),
            "/v1/epochs/demo/lanes/build/queue" => {
                (200, queue("build", &[("a", Value::Null)]).to_string())
            }
            path => panic!("unexpected read {path}"),
        });
        let _pending = api.hold_reply(1, |r| r.path == "/health", body_only);
        let otlp = collector();
        let mut command = cm_command();
        command
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
            .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json");
        assert_eq!(read_with(&api, command)["demand"], "unavailable");
        let all = spans(&otlp, "/v1/traces", "private");
        let requests = api.requests();
        let health = requests.iter().find(|r| r.path == "/health").unwrap();
        let call = api_span(health, &all);
        assert_eq!(call["status"]["code"], 2);
        assert_eq!(attribute(call, "error.type")["stringValue"], reason);
        assert!(attribute(call, "http.response.body.size").is_null());
        assert_eq!(
            attribute(call, "http.response.status_code")["intValue"].as_str(),
            body_only.then_some("200")
        );
    }
}

#[test]
fn health_failure_costs_one_get_and_preserves_the_wait() {
    let api = changing_api(
        vec![work("a", "build", &[])],
        vec![queue("build", &[("a", Value::Null)])],
    );
    let data = read_once(&api);
    assert_eq!(api.requests().len(), 3);
    assert_eq!(data["next"], "wait for the builder on a (build)");
    assert_eq!(data["demand"], "unavailable");
}

#[test]
fn disagreeing_reads_get_one_retry_and_no_action_if_still_changing() {
    let ready = queue("build", &[("a", Value::Null)]);
    let leased = queue("build", &[("a", json!({"kind":"leased"}))]);
    for second in [ready.clone(), leased] {
        let api = changing_api(
            vec![working(false), working(false)],
            vec![ready.clone(), second.clone()],
        );
        let data = read_once(&api);
        if second == ready {
            assert_eq!(api.requests().len(), 4);
            assert_eq!(data["changing"], "a");
            assert!(data["next"].is_null());
        } else {
            assert_eq!(api.requests().len(), 5);
            assert_eq!(data["next"], "wait for the builder on a (build)");
        }
    }
}

#[test]
fn a_withdrawn_submission_is_read_again_before_following_gates() {
    let mut submitted = work("a", "build", &[]);
    submitted["line"]["state"] = json!("submitted");
    submitted["detail"]["standing"] =
        json!({"kind":"submitted","stage":0,"submission":{"adopts":[]}});
    let api = changing_api(
        vec![submitted, working(false)],
        vec![
            queue("build", &[("a", json!({"kind":"leased"}))]),
            queue("build", &[("a", json!({"kind":"leased"}))]),
        ],
    );
    let data = read_once(&api);
    assert_eq!(api.requests().len(), 5);
    assert_eq!(data["steps"][0]["state"], "working");
}

#[test]
fn a_lapsed_claim_ahead_is_not_planned_work() {
    let mut other = working(true);
    other["line"]["card"] = json!("other");
    explain(
        vec![work("a", "build", &[]), other],
        vec![queue(
            "build",
            &[("other", Value::Null), ("a", Value::Null)],
        )],
        None,
        &[
            "1 claimable ahead",
            "next: wait for the builder on a (build)",
        ],
    );
}

fn fault(lane: &str) -> Value {
    let mut card = yield_view();
    card["line"] = json!({"card":"fault","lane":"disputes","state":"planned","subject_lane":lane,"waits_on":[],"stale":[]});
    card["detail"]["role"] =
        json!({"kind":"bug","why":"fault","filed":{"kind":"fault","body":"ab12"}});
    card["history"] = json!([]);
    card
}

#[test]
fn an_escalated_fault_waits_for_its_owner() {
    let mut fault = fault("build");
    fault["line"]["waits_on"] = json!([{"card":"escalation","lane":"disputes"}]);
    let mut escalation = bug_on("escalation", "fault", vec![]);
    escalation["detail"]["role"]["why"] = json!("hand");
    let data = explain(
        vec![work("a", "build", &[]), fault, escalation],
        vec![
            queue("build", &[("a", json!({"kind":"paused","bugs":["fault"]}))]),
            queue(
                "disputes",
                &[
                    ("fault", json!({"kind":"waits","cards":["escalation"]})),
                    ("escalation", Value::Null),
                ],
            ),
        ],
        None,
        &[
            "held: paused by fault",
            "\n  fault on disputes: planned, bug (fault), waits on escalation",
            "\n    escalation on disputes:",
            "next: wait for disputes on escalation",
        ],
    );
    assert_eq!(data["steps"][1]["for_card"], "a");
    assert_eq!(data["steps"][2]["for_card"], "fault");
}

#[test]
fn a_pause_beats_an_agent_wait() {
    explain(
        vec![
            work("a", "build", &[("ready", "test"), ("held", "ci")]),
            work("ready", "test", &[]),
            work("held", "ci", &[]),
            fault("ci"),
        ],
        vec![
            queue(
                "build",
                &[("a", json!({"kind":"waits","cards":["ready","held"]}))],
            ),
            queue("test", &[("ready", Value::Null)]),
            queue("ci", &[("held", json!({"kind":"paused","bugs":["fault"]}))]),
            queue("disputes", &[("fault", Value::Null)]),
        ],
        None,
        &[
            "ready on test: planned, claimable",
            "paused by fault",
            "fault on disputes: planned, bug (fault), claimable",
            "next: cm moves --card fault --epoch demo",
        ],
    );
}

/// The third read contradicts the card or its queue on both attempts.
fn assert_changing(card: Value, queue: Value, path: &'static str, last: Value) {
    let replies = [
        ("/v1/epochs/demo/cards/a", card),
        ("/v1/epochs/demo/lanes/build/queue", queue),
        (path, last),
    ];
    let api = StandIn::start(move |req, n| {
        let (path, reply) = &replies[n % replies.len()];
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, *path);
        (200, reply.to_string())
    });
    assert_eq!(read_once(&api), json!({"changing":"a","next":null}));
    assert_eq!(api.requests().len(), 6);
}

#[test]
fn a_cancelled_dependency_invalidates_the_wait() {
    let mut b = work("b", "build", &[]);
    b["line"]["state"] = json!("cancelled");
    b["detail"]["standing"] = json!({"kind":"cancelled"});
    assert_changing(
        work("a", "build", &[("b", "build")]),
        queue("build", &[("a", json!({"kind":"waits","cards":["b"]}))]),
        "/v1/epochs/demo/cards/b",
        b,
    );
}

#[test]
fn a_new_pause_or_wait_invalidates_promotion() {
    for paused in [true, false] {
        let a = work("a", "build", &[]);
        let mut board: Value = serde_json::from_str(&common::empty_board()).unwrap();
        board["lanes"] = json!([{"lane":"build","paused":paused}]);
        board["cards"] = json!([a["line"], work("b", "build", &[])["line"]]);
        if !paused {
            board["cards"][0]["waits_on"] = json!([{"card":"bug","lane":"disputes"}]);
        }
        assert_changing(
            a,
            queue("build", &[("b", Value::Null), ("a", Value::Null)]),
            "/v1/epochs/demo/board",
            board,
        );
    }
}

#[test]
fn the_ship_step_shows_only_a_live_machine_wait_in_text_and_json() {
    let mut gate = gate_on("a", "work", vec![]);
    gate["line"]["lane"] = json!("ship");
    gate["line"]["state"] = json!("planned");
    gate["detail"]["role"]["gate"] = json!("ship");
    gate["detail"]["notes"] = common::machine_notes();
    let queues = vec![queue("ship", &[("a", Value::Null)])];
    let next = "next: wait for the script on a (ship)";
    let data = explain(
        vec![gate.clone()],
        queues.clone(),
        None,
        &["a on ship: planned", common::MACHINE_WAIT, next],
    );
    assert_eq!(data["steps"][0]["machine_wait"], common::MACHINE_WAIT);

    let mut over = gate.clone();
    over["detail"]["notes"]
        .as_array_mut()
        .unwrap()
        .push(json!({"generation":2,"note":"arming the merge queue for head after removal none"}));
    let data = explain(vec![over], queues, None, &["open, claimable\ndemand", next]);
    assert!(data["steps"][0].get("machine_wait").is_none());

    gate["line"]["state"] = json!("shipped");
    gate["detail"]["standing"] = json!({"kind":"judged","verdict":"accept"});
    let data = explain(
        vec![gate],
        vec![],
        None,
        &["a on ship: shipped, submission 1 stage 1 accepted"],
    );
    assert!(data["steps"][0].get("machine_wait").is_none());
}

#[test]
fn the_last_loop_report_never_changes_a_claimable_place() {
    for (report, text) in [
        (None, "planned, claimable\nlocal plan:"),
        (
            Some(json!({"at": 60, "closed": true})),
            "planned, claimable\n  loop reported build closed at pass time 1970-01-01T00:01:00Z\nlocal plan:",
        ),
        (
            Some(json!({"at": 120, "closed": false})),
            "planned, claimable\n  loop reported build open at pass time 1970-01-01T00:02:00Z\nlocal plan:",
        ),
    ] {
        let mut q = queue("build", &[("a", Value::Null)]);
        if let Some(report) = &report {
            q["loop_report"] = report.clone();
        }
        let data = explain(
            vec![work("a", "build", &[])],
            vec![q],
            None,
            &[text, "next: wait for the builder on a (build)"],
        );
        let step = &data["steps"][0];
        assert_eq!(step.get("loop_report"), report.as_ref());
        assert_eq!(step["queue"]["claimable"]["count"], 0);
    }
}

#[test]
fn the_effective_answer_and_the_last_reading_can_differ() {
    for (answer, date_met) in [("no", false), ("yes", false), ("unknown", true)] {
        let mut wait = release_waits(answer)[0].clone();
        wait["claim"] = json!("c");
        let fact = &mut wait["facts"][0];
        let (last, seen, reason) = if answer == "yes" {
            ("yes", "1.2.3", "published")
        } else {
            ("no", "1.2.2", "waiting for checks")
        };
        fact["last"]["answer"] = json!(last);
        fact["last"]["reason"] = json!(reason);
        fact["last"]["seen"] = json!(seen);
        if answer == "unknown" {
            fact["reason"] = json!("reading expired");
        }
        let mut q = queue("build", &[("a", json!({"kind":"outside"}))]);
        let outside = json!([{"after":"2030-01-01T00:00:00Z","met":date_met},wait]);
        q["cards"][0]["outside"] = outside.clone();
        let data = explain(
            vec![work("a", "build", &[])],
            vec![q],
            Some(TABLE),
            &[
                "after 2030",
                "released lib 1.2.3",
                &format!("answer {answer}"),
                if answer == "unknown" {
                    "reading expired"
                } else {
                    ", last"
                },
                &format!("read {last} at 1970-01-01T00:00:20Z"),
                "s ago, pass 3",
                &format!("saw {seen}"),
                reason,
                if answer == "yes" {
                    ""
                } else {
                    "next pass. An operator with read and plan access can lift the builder's wait with cm unpark a"
                },
                if date_met {
                    "land on ship"
                } else {
                    "next: wait until 2030-01-01T00:00:00Z for a"
                },
            ],
        );
        let step = &data["steps"][0];
        assert_eq!(step["outside"], outside);
        let info = &step["release_waits"][0];
        assert_eq!(info["key"], "lib-1");
        assert!(info["age_seconds"].as_u64().unwrap() > 1_000_000_000);
        assert_eq!(info.get("advice").is_some(), answer != "yes");
        assert_eq!(step.get("date_advice").is_none(), date_met);
    }
    let mut q = queue("review", &[("a", json!({"kind":"outside"}))]);
    q["cards"][0]["outside"] = json!([{"live":"app","met":false}]);
    let data = explain(
        vec![work("a", "review", &[])],
        vec![q],
        Some(TABLE),
        &["planned, held\nlocal plan: no later stages"],
    );
    assert!(data["steps"][0].get("release_waits").is_none());
}

#[test]
fn a_changed_release_target_or_reading_retries_the_snapshot() {
    for field in ["version", "live", "met", "commit", "answer"] {
        let mut before = work("a", "build", &[]);
        let mut after = before.clone();
        let mut wait = release_waits("no")[usize::from(field != "version")].clone();
        before["line"]["outside"] = json!([wait]);
        match field {
            "commit" => wait["facts"][0][field] = json!("def456"),
            "answer" => wait["facts"][0][field] = json!("unknown"),
            "met" => wait[field] = json!(true),
            _ => wait[field] = json!("other"),
        }
        after["line"]["outside"] = json!([wait]);
        let mut q = queue("build", &[("a", json!({"kind":"outside"}))]);
        q["cards"][0]["outside"] = json!([wait]);
        let api = changing_api(vec![before, after], vec![q.clone(), q]);
        let data = read_once(&api);
        assert_eq!(data["steps"][0]["outside"], json!([wait]));
        assert_eq!(api.requests().len(), 4, "{field}");
    }
}

#[test]
fn a_gate_that_gave_back_its_claim_is_itself_unparked() {
    let mut gate = gate_on("a", "work", vec![]);
    gate["line"]["lane"] = json!("review");
    gate["line"]["state"] = json!("planned");
    let mut wait = release_waits("no")[0].clone();
    wait["claim"] = json!("claim-1");
    gate["line"]["outside"] = json!([wait]);
    let data = explain(
        vec![gate],
        vec![queue("review", &[("a", json!({"kind":"outside"}))])],
        None,
        &["released lib 1.2.3", "cm unpark a."],
    );
    let advice = &data["steps"][0]["release_waits"][0]["advice"];
    assert!(advice.as_str().unwrap().contains("cm unpark a."));
}

#[test]
fn preflight_dates_and_release_waits_share_one_subject_read() {
    for (claim, owner) in [("c", "patch"), ("other", "pre")] {
        let (mut patch, mut pre) = preflight_for("patch", "pre");
        let date = json!({"after":"2030-02-01T00:00:00Z","met":false,"claim":"c"});
        let mut wait = release_waits("no")[0].clone();
        wait["claim"] = json!(claim);
        pre["line"]["outside"] = json!([date, wait]);
        patch["line"]["outside"] = json!([date]);
        let data = explain(
            vec![pre, patch],
            vec![queue("screen", &[("pre", json!({"kind":"outside"}))])],
            None,
            &[
                "cm unpark patch.",
                "released lib 1.2.3",
                &format!("cm unpark {owner}."),
                "next: wait until 2030-02-01T00:00:00Z for pre",
            ],
        );
        let advice = data["steps"][0]["release_waits"][0]["advice"]
            .as_str()
            .unwrap();
        assert!(advice.ends_with(&format!("cm unpark {owner}.")));
    }
}
