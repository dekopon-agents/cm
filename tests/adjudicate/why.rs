//! Run both presentations of the same read. Only health, card and queue reads exist.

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

/// Every part must appear in this order. The last one must end the output.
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
    let api = StandIn::start(move |req, _| {
        if req.path == "/health" {
            let mut health: Value = serde_json::from_str(common::HEALTH).unwrap();
            health["open"] = json!(["demo"]);
            if let Some(age) = poll {
                health["runner_polled_ago"] = json!(age);
            }
            return (200, health.to_string());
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
            .args(["why", "a", "--epoch", "demo"])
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
                assert_eq!(bearer(req)["scope"], "read");
            }
            assert!(seen.insert(req.path.clone()), "repeated {}", req.path);
        }
        out
    };
    let plain = text(&run(&[])).0;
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
fn behind_only_claimable_cards() {
    let data = explain(
        vec![work("a", "build", &[])],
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
            "\n  ~pre~1 on screen: planned, preflight open, 5 claimable ahead\n    - one\n    - two\n    - three\n    ... and 2 more\nlocal plan:",
            "next: wait for the screen worker on a~pre~1",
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
    let mut a = work("a", "build", &[("pre", "screen")]);
    a["detail"]["role"]["preflight"] = json!("pre");
    let mut pre = gate_on("pre", "a", vec![]);
    pre["line"]["lane"] = json!("screen");
    pre["line"]["state"] = json!("planned");
    pre["detail"]["role"] = json!({"kind":"preflight","pin":1});
    (a, pre)
}

#[test]
fn waiting_preflight() {
    let (a, pre) = preflight();
    let data = explain(
        vec![a, pre],
        vec![
            queue("build", &[("a", json!({"kind":"preflight"}))]),
            queue("screen", &[("other", Value::Null), ("pre", Value::Null)]),
        ],
        None,
        &[
            "held: preflight",
            "\n  pre on screen: planned, preflight open",
            "1 claimable ahead\n    - other",
            "next: wait for the screen worker on pre",
        ],
    );
    assert_eq!(data["runner"], json!({"status":"recent","seconds_ago":599}));
    assert_eq!(data["steps"][1]["kind"], "preflight");
    assert_eq!(
        data["steps"][1]["queue"]["claimable"]["ahead"],
        json!(["other"])
    );
}

#[test]
fn stale_or_absent_poll_calls_for_the_operator() {
    for (age, description, expected) in [
        (
            Some(600),
            "runner poll stale (10m ago)",
            json!({"status":"stale","seconds_ago":600}),
        ),
        (
            None,
            "no runner poll since API startup",
            json!({"status":"never"}),
        ),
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
                &format!("next: {description}. Check demo runner. Restart if stopped."),
            ],
            &[],
            age,
        );
        assert_eq!(data["runner"], expected);
    }
}

#[test]
fn two_deep() {
    let data = explain(
        vec![
            work("a", "build", &[("b", "build")]),
            work("b", "build", &[("c", "owner")]),
            work("c", "owner", &[]),
        ],
        vec![
            queue(
                "build",
                &[
                    ("a", json!({"kind":"waits","cards":["b"]})),
                    ("b", json!({"kind":"waits","cards":["c"]})),
                ],
            ),
            queue("owner", &[("c", Value::Null)]),
        ],
        None,
        &[
            "a on build: planned, waits on 1 card",
            "\n  b on build: planned, waits on 1 card",
            "\n    c on owner: planned",
            "next: wait for owner on c",
        ],
    );
    let steps = data["steps"].as_array().unwrap();
    assert!(data["runner"].is_null());
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[1]["queue"]["held"]["cards"], json!(["c"]));
    assert_eq!(steps[2]["for_card"], "b");
    assert_eq!(steps[2]["lane"], "owner");
    assert_eq!(steps[2]["state"], "planned");
}

#[test]
fn a_free_dependency_can_move_while_another_waits() {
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
            "next: cm work --lane review --card free --epoch demo",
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
fn explicit_lanes_override_config_and_follow_the_work_command() {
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
            &format!("next: cm work --lane review --card a --lanes '{path}' --epoch demo"),
        ],
        &["--lanes", path],
        Some(0),
    );
    assert_eq!(data["local_plan"]["later_stages"], json!([]));
}

fn review(table: Option<&str>, end: &[&str]) -> Value {
    let mut a = work("a", "build", &[("pending", "review")]);
    let submit = submitted(20, "a", 2, &["check"]);
    let opened = verdict(21, "check", "accept", "green", &["pending", "accepted"]);
    a["history"] = json!([submitted(10, "a", 1, &["old"]), submit]);
    a["detail"]["submissions"] = json!(2);
    a["detail"]["standing"] = json!({"kind":"submitted","stage":1,"submission":{"adopts":[]}});
    a["line"]["state"] = json!("submitted");
    let mut check = gate_view("check", 2, opened.clone());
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

#[test]
fn current_review() {
    let data = review(
        Some(TABLE),
        &[
            "local plan: audit -> land on ship",
            "next: cm work --lane review --card pending --epoch demo",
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
                "next: wait for the review worker on pending",
            ],
        );
        assert!(data["local_plan"]["unknown"].is_string());
        assert!(data["local_plan"].get("later_stages").is_none());
    }
}

#[test]
fn refused() {
    let (mut a, mut pre) = preflight();
    a["line"]["waits_on"] = json!([{"card":"decision","lane":"owner"}]);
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
            queue("owner", &[("decision", Value::Null)]),
        ],
        None,
        &[
            "waits on 1 card",
            "preflight refused (fix)",
            "decision on owner: planned, bug (refusal)",
            "next: wait for owner on decision",
        ],
    );
    assert_eq!(data["steps"][2]["why"], "refusal");
    assert_eq!(data["steps"][1]["verdict"], "fix");
}

#[test]
fn lane_and_counter_holds() {
    for (hold, reason, next) in [
        (
            json!({"kind":"paused","bugs":["fault"]}),
            "paused by fault",
            "cm moves --card fault --epoch demo",
        ),
        (
            json!({"kind":"full"}),
            "full",
            "wait for a build worker to free a slot",
        ),
        (
            json!({"kind":"capped","counter":"rounds"}),
            "capped on rounds",
            "wait for the owner on a",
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
