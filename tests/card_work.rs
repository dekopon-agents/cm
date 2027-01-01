//! Exercise both report formats without the service or a forge checkout.

#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::process::Output;

use common::{StandIn, cm_command, text, token, tool};
use serde_json::{Value, json};

#[derive(Default)]
struct Fixture {
    events: Vec<Value>,
    board: Vec<Value>,
    spend: String,
    remote: Vec<Value>,
}

fn line(card: &str, state: &str) -> Value {
    json!({"card":card,"lane":"build","state":state,"stale":[],"waits_on":[]})
}

fn pull() -> Value {
    json!({"kind":"pull","pull":"https://example.org/project/repo/pull/12","head":"ab","patch":"cd"})
}

impl Fixture {
    fn event(&mut self, at: u64, event: Value) {
        self.events.push(
            json!({"seq": self.events.len()+1, "at":at, "actor":"worker",
            "verb":event["verb"],"event":event}),
        );
    }

    fn claim(&mut self, at: u64, card: &str, generation: u64, lane: &str, launch: &str) {
        self.event(at, json!({"verb":"claim","lane":lane,"launch":launch}));
        self.events.last_mut().unwrap()["receipt"] =
            json!({"kind":"claimed","card":card,"generation":generation});
    }

    fn run(&mut self, card: &str, lane: &str, launch: &str, end: u64, cost: Option<f64>) {
        let record = json!({"epoch":"DEMO", "card":card, "lane":lane, "launch":launch,
            "ended_at":end, "cost_usd":cost,
            "usage":{"input_tokens":5,"cached_input_tokens":1,"output_tokens":100}});
        self.spend.push_str(&format!("{record}\n"));
    }

    fn submit(&mut self, at: u64, card: &str, generation: u64) {
        self.event(at, json!({"verb":"submit","card":card,"generation":generation,"revision":pull(),"adopts":[]}));
    }

    fn fixture(&self) -> (tempfile::TempDir, StandIn) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        token(root, "demo", "read", None);
        // Any request for another epoch's runs is unexpected below.
        token(root, "other", "read", None);
        fs::create_dir(root.join("cm")).unwrap();
        fs::write(root.join("cm/spend.jsonl"), &self.spend).unwrap();
        fs::write(root.join("cm/spend.reset"), self.spend.len().to_string()).unwrap();
        tool(
            root,
            "gh",
            r#"
test "$*" = "pr view https://example.org/project/repo/pull/12 --json additions,deletions,mergedAt" || exit 1
echo '{"additions":70,"deletions":11,"mergedAt":"1970-01-01T01:01:00Z"}'"#,
        );
        let cost = json!({"input_tokens":0,"output_tokens":0,"cached_input_tokens":0,"unknown":0});
        let board = json!({"cards":self.board, "lanes":[], "forces":0, "preflight_rejections":0,
            "costs":{"work":cost,"gate":cost,"preflight":cost,"triage":cost,"waste":cost}});
        let events = json!({"entries":self.events, "page":"all", "lineage":"one"});
        let remote = self.remote.clone();
        let api = StandIn::start(move |req, _| {
            assert_eq!(req.method, "GET");
            let reply = match req.path.as_str() {
                "/v1/epochs/demo/runs?limit=512" => {
                    json!({"runs":remote,"by_model":{},"by_stage":{}})
                }
                "/v1/epochs/demo/events" => events.clone(),
                "/v1/epochs/demo/board" => board.clone(),
                // Shipped work has disappeared from the live board.
                "/v1/epochs/demo/cards/item" => json!({
                    "line":line("item","shipped"), "history":[], "lineage":"one",
                    "detail":{"generation":2,"submissions":2,"edits":0,"notes":[],
                        "counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
                        "seat":{"band":"work","position":1},
                        "role":{"kind":"work","commits":[],"moves":0,"pin":1,"relies_on":[],
                            "file":{"hash":"00","reference":"file"}},
                        "standing":{"kind":"done","submission":{"revision":pull(),"adopts":[]}}
                    }
                }),
                other => panic!("unexpected request {other}"),
            };
            (200, reply.to_string())
        });
        (dir, api)
    }

    fn execute(&self, args: &[&str]) -> Output {
        let (dir, api) = self.fixture();
        cm_command()
            .env("CM_API", api.url)
            .env("CM_TOKEN_DIR", dir.path())
            .env("XDG_STATE_HOME", dir.path())
            .env("PATH", dir.path())
            .args(["--epoch", "demo", "card", "work"])
            .args(args)
            .output()
            .unwrap()
    }

    fn show(&self, args: &[&str]) -> String {
        let out = self.execute(args);
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{stderr}");
        stdout
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut flags = vec!["--json"];
        flags.extend(args);
        serde_json::from_str(&self.show(&flags)).unwrap()
    }
}

fn eight_runs() -> Fixture {
    let mut f = Fixture::default();
    f.board.push(line("before", "cancelled"));
    f.submit(5, "before", 1);
    for (i, (card, lane, generation, outcome)) in [
        ("item~pre~1", "preflight", 1, "accept"),
        ("item", "build", 1, "submit"),
        ("item~review-a~1", "a", 1, "fix"),
        ("item~review-b~1", "b", 1, "accept"),
        ("item~review-a~1~bug~1", "triage", 1, "resume"),
        ("item", "build", 2, "submit"),
        ("ITEM~review-a~2", "a", 1, "accept"),
        ("item~review-b~2", "b", 1, "accept"),
    ]
    .into_iter()
    .enumerate()
    {
        let n = i as u64 + 1;
        let start = 60 + 360 * i as u64;
        let end = start + 120;
        let launch = format!("run-{n}");
        f.claim(start, card, generation, lane, &launch);
        f.run(
            card,
            lane,
            &launch.to_uppercase(),
            end - 1,
            Some(n as f64 / 4.),
        );
        match outcome {
            "submit" => f.submit(end,card,generation),
            "resume" => f.event(end,json!({"verb":"submit","card":card,"generation":1,"result":"resume",
                "revision":{"kind":"commit","commit":"ff"},"adopts":[]})),
            verdict => f.event(end,json!({"verb":"verdict","card":card,"generation":1,"verdict":verdict,"findings":[]})),
        }
    }
    // A red check is no review's return.
    f.event(2900,json!({"verb":"verdict","card":"item~check~2","generation":1,"verdict":"fix","findings":[]}));
    // A script's claim contributes no model time.
    f.claim(3000, "item~ship~2", 1, "ship", "script");
    f.event(3700,json!({"verb":"verdict","card":"item~ship~2","generation":1,"verdict":"accept","findings":[]}));
    f.run("item-extra", "build", "extra", 10, Some(99.));
    f.spend.push_str("{\"epoch\":\"other\",\"card\":\"item\",\"lane\":\"build\",\"launch\":\"run-2\",\"ended_at\":1,\"cost_usd\":99}\n");
    f
}

#[test]
fn eight_runs_include_claims_across_reset_and_exclude_other_epochs() {
    let f = eight_runs();
    let args = ["--card", "item"];
    let row = f.json(&args);
    assert_eq!(row["runs"], 8);
    assert_eq!(row["minutes"], 16.);
    assert_eq!(row["output_tokens"], 800);
    assert_eq!(row["cost_usd"], 9.);
    assert_eq!(row["unknown"], 0);
    assert_eq!(row["lines_changed"], 81);
    assert_eq!(row["review_returns"], 1);
    assert_eq!(row["shipped"], true);
    assert_eq!(row["elapsed_minutes"], 60.);
    assert_eq!(row["predecessor"], "before");
    for (kind, runs, cost) in [
        ("preflight", 1, 0.25),
        ("build", 2, 2.),
        ("review", 4, 5.5),
        ("triage", 1, 1.25),
    ] {
        assert_eq!(
            row["by_kind"][kind],
            json!({"runs":runs,"minutes":runs as f64*2.,
            "output_tokens":100*runs,"cost_usd":cost,"unknown":0})
        );
    }
    let plain = f.show(&args);
    assert_eq!(plain.lines().count(), 6);
    assert!(plain.starts_with("item  8 runs  16.00 min  800 tokens  $9.00"));
    assert!(plain.contains("shipped  PR from before"));
    assert!(plain.contains("review  4 runs  8.00 min  400 tokens  $5.50"));
}

#[test]
fn shipped_cards_rank_known_cost_and_take_each_columns_median() {
    let mut f = eight_runs();
    f.board.push(line("small", "shipped"));
    f.board.push(line("open", "submitted"));
    f.claim(4000, "small", 1, "merge", "one");
    f.run("small", "merge", "one", 4010, Some(1.));
    f.run("small", "merge", "one", 4020, None);
    f.event(
        4060,
        json!({"verb":"release","card":"small","generation":1,"reason":"retry"}),
    );
    f.run("open", "build", "two", 4000, Some(500.));
    let report = f.json(&[]);
    assert_eq!(report["cards"].as_array().unwrap().len(), 2);
    assert_eq!(report["cards"][0]["card"], "item");
    assert_eq!(report["cards"][1]["card"], "small");
    assert_eq!(
        report["median"],
        json!({"runs":5.,"minutes":8.5,"output_tokens":500.,
        "cost_usd":5.,"unknown":0.5,"lines_changed":81.,"review_returns":0.5,"elapsed_minutes":60.})
    );
    let small = f.json(&["--card", "SMALL"]);
    assert_eq!(
        small["by_kind"]["merge"],
        json!({"runs":2,"minutes":1.,"output_tokens":200,"cost_usd":1.,"unknown":1})
    );
    let plain = f.show(&[]);
    assert_eq!(plain.lines().count(), 4);
    assert!(plain.contains("\nsmall  2 runs  1.00 min  200 tokens  $1.00  1 unpriced"));
    assert!(plain.contains("\nMedian  5 runs  8.50 min  500 tokens  $5.00"));
}

#[test]
fn unpriced_runs_are_never_free_and_cancelled_claims_stop_at_cancellation() {
    let mut f = Fixture::default();
    f.board.push(line("waiting", "cancelled"));
    let mut bug = line("ticket", "cancelled");
    bug["subject"] = json!("waiting");
    bug["lane"] = json!("triage");
    f.board.push(bug);
    f.claim(60, "ticket", 1, "triage", "first");
    f.run("ticket", "triage", "first", 400, None);
    f.event(
        150,
        json!({"verb":"cancel","card":"ticket","reason":"stop","dependents":"keep"}),
    );
    let args = ["--card", "waiting"];
    let row = f.json(&args);
    assert_eq!(row["shipped"], false);
    assert_eq!(
        row["by_kind"]["triage"],
        json!({"runs":1,"minutes":1.5,"output_tokens":100,"cost_usd":null,"unknown":1})
    );
    let plain = f.show(&args);
    assert!(plain.contains("unknown  1 unpriced"));
    assert!(!plain.contains("$0.00"));
    assert_eq!(
        f.json(&[]),
        json!({"cards":[],"median":null,"sources":{"api":0,"outbox":0}})
    );
}

#[test]
fn interrupted_claim_ends_at_last_run_and_new_generations_count_separately() {
    let mut f = Fixture::default();
    f.board.push(line("topic~part~1", "working"));
    let id = "topic~part~1";
    f.claim(60, id, 1, "build", "a");
    f.run(id, "build", "a", 120, None);
    f.run(id, "build", "a", 150, None);
    // Expiry without a lapse row must not charge the gap before the retry.
    f.claim(600, id, 2, "build", "b");
    f.run(id, "build", "b", 610, Some(0.));
    f.event(660, json!({"verb":"lapse","card":id,"generation":2}));
    f.claim(900, id, 3, "build", "c");
    f.run(id, "build", "c", 960, Some(1.));
    f.event(
        1020,
        json!({"verb":"ask","card":id,"generation":3,"reason":"help"}),
    );
    f.event(
        1030,
        json!({"verb":"file","filing":{"kind":"hand","card":id},"reason":"follow up"}),
    );
    f.events.last_mut().unwrap()["receipt"] = json!({"kind":"filed","bug":"ticket"});
    f.claim(1200, "ticket", 1, "triage", "d");
    f.remote.push(
        json!({"id":"0123456789abcdef0123456789abcdef","epoch":"demo","card":"ticket",
        "stage":"triage","launch":"d","ended":1230,"output_tokens":17,"cost_usd":2.,
        "model":"example","effort":"high","harness":"test","client_version":"old","record":null}),
    );
    let row = f.json(&["--card", id]);
    assert_eq!(row["sources"], json!({"api":1,"outbox":4}));
    assert_eq!(row["by_kind"]["triage"]["output_tokens"], 17);
    assert_eq!(
        row["by_kind"]["build"],
        json!({"runs":4,"minutes":4.5,"cost_usd":1.,"unknown":2,"output_tokens":400})
    );
    assert_eq!(row["by_kind"]["triage"]["minutes"], 0.5);
    assert_eq!(row["minutes"], 5.);
    assert_eq!(row["elapsed_minutes"], Value::Null);
}

#[test]
fn missing_prices_sort_after_known_zero_and_do_not_lower_the_median() {
    let mut f = Fixture::default();
    for (name, price) in [("a", None), ("b", Some(0.)), ("c", Some(8.))] {
        f.board.push(line(name, "shipped"));
        f.run(name, "build", name, 60, price);
    }
    f.board.push(line("empty", "shipped"));
    let rows = f.json(&[]);
    for (index, name) in ["c", "b", "a", "empty"].iter().enumerate() {
        assert_eq!(rows["cards"][index]["card"], *name);
    }
    assert_eq!(rows["cards"][3]["runs"], 0);
    assert_eq!(rows["median"]["cost_usd"], 4.);
    assert_eq!(rows["median"]["runs"], 1.);
}

#[test]
fn unreadable_history_names_the_bad_line_instead_of_printing_partial_totals() {
    let mut f = eight_runs();
    f.spend.push_str("{\n");
    let out = f.execute(&[]);
    let (stdout, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(stdout.is_empty());
    assert!(stderr.contains("spend.jsonl: line 11:"), "{stderr}");
}

#[test]
fn forced_gates_and_restored_claims_stop_without_becoming_work_cards() {
    let mut f = Fixture::default();
    f.board.push(line("small", "shipped"));
    let gate = "small~review~1";
    f.claim(0, gate, 1, "review", "a");
    f.run(gate, "review", "a", 50, Some(0.5));
    f.event(60,json!({"verb":"force","card":gate,"reason":"done","form":{"kind":"ship","verdict":"accept"}}));
    f.claim(100, "small", 1, "build", "b");
    f.run("small", "build", "b", 140, Some(1.));
    f.events.push(
        json!({"seq":4,"at":220,"actor":"admin","verb":"restore","receipt":{"kind":"restored"}}),
    );
    let report = f.json(&[]);
    assert_eq!(report["cards"][0]["minutes"], 3.);
    assert_eq!(report["cards"][0]["runs"], 2);
}
