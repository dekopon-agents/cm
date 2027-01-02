//! A lane that lists a second engine, on another harness, and cards that name it.

use super::*;

/// The second engine's own command, told apart by what it prints.
const SECOND: &str = "echo 'the second command'\n";

impl Rig {
    /// `build` on Codex with a Claude second engine.
    pub(super) fn two_engines(&self) {
        let table = self.path(LANES);
        let text = fs::read_to_string(&table).unwrap();
        let first = r#"effort = "high", "#;
        assert!(text.contains(first));
        let also = r#"effort = "high", also = [{ harness = "claude-print", model = "claude-model-b", effort = "low" }], "#;
        fs::write(&table, text.replace(first, also)).unwrap();
        tool(&self.path("bin"), "second", &format!("{SECOND}{HARNESS}"));
        create(&self.path("home/.claude-other"));
        self.settings(&format!(
            "{}{}",
            default_harnesses().replace(
                r#"claude-print = ["harness""#,
                r#"claude-print = ["second""#
            ),
            self.lane_settings("build", ""),
        ));
    }

    fn used(&self, account: &str, weekly: u32) {
        let reading = json!([{ "usage": { "secondary": { "usedPercent": weekly } } }]);
        fs::write(
            self.path(&format!("home/gauge-{account}.json")),
            reading.to_string(),
        )
        .unwrap();
    }

    fn log_of(&self, claim: &Request) -> String {
        let launch = claim.json()["launch"].as_str().unwrap().to_owned();
        fs::read_to_string(self.path(&format!("logs/build/{launch}.log"))).unwrap()
    }
}

const NAMED: &str = "claude-model-b";

/// The card's name says what it names: `plain` cards name no model.
fn model(card: &str) -> Option<&str> {
    match card.split('-').next().unwrap() {
        "named" => Some(NAMED),
        "unlisted" => Some("model-elsewhere"),
        _ => None,
    }
}

pub(super) fn view(card: &str, model: Option<&str>) -> (u16, String) {
    let mut view = expired_view(&json!("past"), 1);
    view["line"] = named::card(card, "build");
    if let Some(model) = model {
        view["detail"]["role"]["model"] = json!(model);
    }
    (200, view.to_string())
}

fn read_of(req: &Request) -> Option<&str> {
    req.path.strip_prefix("/v1/epochs/demo/cards/")
}

fn first() -> Value {
    json!({"harness": "codex-exec", "model": "model-a", "effort": "high"})
}

fn second() -> Value {
    json!({"harness": "claude-print", "model": NAMED, "effort": "low"})
}

/// A claim as the API answers it, with the engine of a card that names a model.
fn claim_of(req: &Request, base: &str) -> Value {
    let mut reply = claimed(req, base);
    match model(req.json()["card"].as_str().unwrap()) {
        Some(NAMED) => reply["engine"] = second(),
        Some(_) => reply["engine"] = first(),
        None => {}
    }
    reply
}

fn serve(state: Api) -> StandIn {
    StandIn::start(move |req, _| {
        if let Some(card) = read_of(req) {
            return view(card, model(card));
        }
        if req.path.ends_with("/claims") {
            return (200, claim_of(req, &state.base).to_string());
        }
        state.answer(req)
    })
}

/// Runs one pass, waits for `workers` to report, and returns each claimed card and the log.
fn one_pass(rig: &Rig, api: &StandIn, workers: usize) -> (Vec<String>, String) {
    let runner = rig.run(api, "60");
    calls(api, "/health", 1);
    calls(api, "/asks", workers);
    let log = text(&runner.stop()).1;
    let mut cards: Vec<_> = requests(api, "/claims")
        .iter()
        .map(|req| req.json()["card"].as_str().unwrap().to_owned())
        .collect();
    cards.sort();
    assert_eq!(requests(api, "/starts").len(), cards.len(), "{log}");
    (cards, log)
}

#[test]
fn lanes_read_their_cards_engines_together() {
    let rig = Rig::new();
    let expected = [("build", "a"), ("check", "c"), ("review", "e")];
    let mut state = starts::three(&rig, 1);
    // A worker exit can wake another pass before we stop the loop.
    for lane in state.demand["lanes"].as_array_mut().unwrap() {
        lane["claimable"].as_array_mut().unwrap().truncate(1);
    }
    rig.two_engines();
    let api = serve(state);
    let first = api.hold(1, |r| read_of(r).is_some());
    let runner = rig.run(&api, "60");
    for (_, card) in expected {
        calls(&api, &format!("/cards/{card}"), 1);
    }
    drop(first);
    for (_, card) in expected {
        calls(&api, &format!("/claim-{card}/asks"), 1);
    }
    runner.stop();
    assert_eq!(requests(&api, "/starts").len(), expected.len());
    assert_eq!(requests(&api, "/claims").len(), expected.len());
    for (name, card) in expected {
        starts::check_launches(&api, name, &[card]);
    }
}

#[test]
fn a_card_runs_on_the_engine_it_names_and_its_records_say_so() {
    let rig = Rig::new();
    rig.two_engines();
    let cards = ["named-1", "plain-1", "unlisted-1"];
    let api = serve(rig.basic(vec![lane("build", &cards, 3, 0)]));
    let (started, log) = one_pass(&rig, &api, 3);
    assert_eq!(started, cards, "{log}");
    let rows = until(|| {
        let rows = fs::read_to_string(rig.path("state/cm/spend.jsonl")).ok()?;
        (rows.lines().count() == 3).then_some(rows)
    });
    let rows: Vec<Value> = rows
        .lines()
        .map(|row| serde_json::from_str(row).unwrap())
        .collect();
    let profile = rig.path("home/.claude-other");
    let profile = profile.to_str().unwrap();
    for claim in requests(&api, "/claims") {
        let card = claim.json()["card"].as_str().unwrap().to_owned();
        let on_second = card == "named-1";
        let (engine, kit, profile) = if on_second {
            (second(), "claude-model-b low", profile)
        } else {
            (first(), "model-a high", "none")
        };
        rig.assert_worker(&claim, "build", &card, kit, profile);
        let said = rig.log_of(&claim).contains("the second command");
        assert_eq!(said, on_second, "{card}");
        let row = rows.iter().find(|row| row["card"] == card).unwrap();
        let launch = claim.json()["launch"].as_str().unwrap().to_owned();
        let launched = log
            .lines()
            .find(|line| line.contains("agent launched") && line.contains(&launch))
            .unwrap();
        for key in ["harness", "model", "effort"] {
            assert_eq!(row[key], engine[key], "{card} {key}");
            let field = format!("{key}={}", engine[key]);
            assert!(launched.contains(&field), "{field}: {launched}");
        }
    }
}

/// Codex reports tokens and no cost, so its row shows the price it was given.
#[test]
fn a_card_is_priced_at_the_rates_of_the_engine_it_names() {
    let rig = Rig::new();
    let table = rig.path(LANES);
    let text = fs::read_to_string(&table).unwrap();
    let first = r#"effort = "high", "#;
    let also = r#"effort = "high", also = [{ harness = "codex-exec", model = "model-b", effort = "low" }], "#;
    fs::write(&table, text.replace(first, also)).unwrap();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let rates = "model-b = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }";
    assert!(settings.contains(rates), "{settings}");
    let dearer = "model-b = { input = 20, cached_input = 5, cache_write = 30, output = 80 }";
    rig.settings(&settings.replace(rates, dearer));
    let usage = r#"{"usage":{"input_tokens":1000000,"cached_input_tokens":1000000,"output_tokens":500000}}"#;
    tool(
        &rig.path("bin"),
        "harness",
        &format!("{HARNESS}\necho '{usage}'\n"),
    );
    let state = rig.basic(vec![lane("build", &["named-1", "plain-1"], 2, 0)]);
    let on_b = |card: &str| card == "named-1";
    let api = StandIn::start(move |req, _| {
        if let Some(card) = read_of(req) {
            return view(card, on_b(card).then_some("model-b"));
        }
        if req.path.ends_with("/claims") {
            let mut reply = claimed(req, &state.base);
            if on_b(req.json()["card"].as_str().unwrap()) {
                reply["engine"] =
                    json!({"harness": "codex-exec", "model": "model-b", "effort": "low"});
            }
            return (200, reply.to_string());
        }
        state.answer(req)
    });
    let (_, log) = one_pass(&rig, &api, 2);
    let rows = until(|| {
        let rows = fs::read_to_string(rig.path("state/cm/spend.jsonl")).ok()?;
        (rows.lines().count() == 2).then_some(rows)
    });
    for row in rows.lines() {
        let row: Value = serde_json::from_str(row).unwrap();
        let cost = if row["card"] == "named-1" { 45. } else { 4.5 };
        assert_eq!(row["cost_usd"], cost, "{row} {log}");
    }
}

#[test]
fn a_lane_of_one_engine_reads_no_card_before_it_starts() {
    let rig = Rig::new();
    let api = serve(rig.basic(vec![lane("build", &["named-1"], 1, 0)]));
    let runner = rig.run(&api, "60");
    calls(&api, "/starts", 1);
    runner.stop();
    assert!(!api.requests().iter().any(|req| read_of(req).is_some()));
}

/// Neither card is a stall either, though nothing was written for two days.
#[test]
fn a_card_whose_account_is_held_leaves_its_slot_to_the_next() {
    let rig = Rig::new();
    rig.two_engines();
    rig.used("claude:other", 90);
    let cards = ["named-1", "plain-1", "plain-2"];
    let mut state = rig.basic(vec![lane("build", &cards, 1, 0)]);
    state.events[0]["at"] = json!(rig.now - 2 * 86_400);
    let api = serve(state);
    let (started, log) = one_pass(&rig, &api, 1);
    assert_eq!(started, ["plain-1"], "{log}");
    assert!(
        log.contains("build held (claude:other weekly gauge: 90% weekly"),
        "{log}"
    );
    assert!(requests(&api, "/stalls").is_empty(), "{log}");
}

#[test]
fn a_card_starts_on_its_own_account_while_the_first_engines_is_held() {
    let rig = Rig::new();
    rig.two_engines();
    rig.used("codex", 95);
    let cards = ["plain-1", "named-1", "unlisted-1", "named-2"];
    let api = serve(rig.basic(vec![lane("build", &cards, 4, 0)]));
    let (started, log) = one_pass(&rig, &api, 2);
    assert_eq!(started, ["named-1", "named-2"], "{log}");
    assert!(log.contains("build held (codex weekly gauge: 95%"), "{log}");
}

fn reads_while_both_held(rig: &Rig, lanes: Vec<Value>, codex_lane: &str) -> Vec<String> {
    rig.two_engines();
    rig.used("codex", 95);
    rig.used("claude:other", 95);
    let mut state = rig.basic(lanes);
    state.events[0]["at"] = json!(rig.now - 2 * 86_400);
    let api = serve(state);
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let log = text(&runner.stop()).1;
    let requests = api.requests();
    let pass = &requests[..=requests.iter().position(|r| r.path == "/health").unwrap()];
    let mut providers: Vec<_> = pass
        .iter()
        .filter(|r| r.path.ends_with("/quota/admit"))
        .map(|r| r.json()["provider"].as_str().unwrap().to_owned())
        .collect();
    providers.sort();
    assert_eq!(
        providers,
        ["anthropic-subscription", "openai-chatgpt-subscription"]
    );
    assert!(
        log.contains(&format!("{codex_lane} held (codex weekly")),
        "{log}"
    );
    assert!(log.contains("build held (claude:other weekly"), "{log}");
    for suffix in ["/starts", "/claims", "/stalls"] {
        assert!(
            !pass.iter().any(|r| r.path.ends_with(suffix)),
            "{suffix}: {log}"
        );
    }
    pass.iter().filter_map(read_of).map(str::to_owned).collect()
}

#[test]
fn a_lane_stops_reading_cards_when_both_providers_are_held() {
    let rig = Rig::new();
    let cards = ["plain-1", "named-1", "plain-2", "named-2"];
    let reads = reads_while_both_held(&rig, vec![lane("build", &cards, 1, 0)], "build");
    assert_eq!(reads, ["plain-1", "named-1"]);
}

#[test]
fn lanes_stop_reading_cards_when_they_learn_holds_from_each_other() {
    let rig = Rig::new();
    rig.configure(&["build", "check"].map(|lane| (lane, "codex-exec", "model-a", "high")));
    let lanes = vec![
        lane("build", &["named-1", "plain-2"], 1, 0),
        lane("check", &["plain-1", "plain-3"], 1, 0),
    ];
    let mut reads = reads_while_both_held(&rig, lanes, "check");
    reads.sort();
    assert_eq!(reads, ["named-1", "plain-1"]);
}

#[test]
fn a_card_that_cannot_be_read_waits_and_the_next_one_goes() {
    let rig = Rig::new();
    rig.two_engines();
    let state = rig.basic(vec![lane("build", &["named-1", "plain-1"], 1, 0)]);
    let api = StandIn::start(move |req, _| match read_of(req) {
        Some("named-1") => (503, problem("store", "card unavailable")),
        Some(card) => view(card, model(card)),
        None => state.answer(req),
    });
    let (started, log) = one_pass(&rig, &api, 1);
    assert_eq!(started, ["plain-1"], "{log}");
    assert_eq!(requests(&api, "/cards/named-1").len(), 2);
    assert!(log.contains("cannot read the model named-1 names"), "{log}");
}

/// The card's model is changed between the loop's read and the claim, each way round. The
/// next pass reads the card again and starts it on the engine it names by then.
#[test]
fn a_claim_for_another_engine_goes_back_as_a_setup_failure() {
    for (read, claimed_on) in [(None, Some(NAMED)), (Some(NAMED), None)] {
        let rig = Rig::new();
        rig.two_engines();
        let state = rig.basic(vec![]);
        let (claims, releases) = (Cell::new(0), Cell::new(0));
        let api = StandIn::start(move |req, _| {
            if req.path == DEMAND {
                let room = u32::from(claims.get() == releases.get());
                return (
                    200,
                    json!({"lanes": [lane("build", &["card"], room, 0)]}).to_string(),
                );
            }
            if let Some(card) = read_of(req) {
                return view(
                    card,
                    if releases.get() == 0 {
                        read
                    } else {
                        claimed_on
                    },
                );
            }
            if req.path.ends_with("/claims") {
                claims.set(claims.get() + 1);
                let mut reply = claimed(req, &state.base);
                if claimed_on.is_some() {
                    reply["engine"] = second();
                }
                return (200, reply.to_string());
            }
            if req.path.ends_with("/release") {
                releases.set(releases.get() + 1);
            }
            state.answer(req)
        });
        let runner = rig.run(&api, "1");
        calls(&api, "/asks", 1);
        let log = text(&runner.stop()).1;
        let released = requests(&api, "/release");
        assert_eq!(released.len(), 1, "{log}");
        assert_eq!(released[0].json()["setup"], true);
        let reason = released[0].json()["reason"].as_str().unwrap().to_owned();
        let expected = match claimed_on {
            Some(_) => {
                "card is to run on claude-print claude-model-b at low, and this agent was \
                 started on codex-exec model-a at high. It ran nothing"
            }
            None => {
                "card is to run on the lane's first engine, and this agent was started on \
                 claude-print claude-model-b at low. It ran nothing"
            }
        };
        assert_eq!(reason, expected);
        let claims = requests(&api, "/claims");
        assert_eq!(claims.len(), 2, "{log}");
        assert!(!rig.log_of(&claims[0]).contains("kit="), "{log}");
        let kit = match claimed_on {
            Some(_) => "kit=claude-model-b low",
            None => "kit=model-a high",
        };
        assert!(rig.log_of(&claims[1]).contains(kit), "{log}");
    }
}

#[test]
fn a_second_engine_without_a_command_is_the_lanes_fault() {
    let find = r#"claude-print = ["second", "{model}", "{effort}"]"#;
    let said = "harness claude-print has no command in settings";
    let rig = Rig::new();
    rig.two_engines();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    assert!(settings.contains(find), "{settings}");
    rig.settings(&settings.replace(find, ""));
    let api = serve(rig.basic(vec![lane("build", &["plain-1"], 1, 0)]));
    let (started, log) = one_pass(&rig, &api, 0);
    assert!(started.is_empty(), "{log}");
    assert!(
        log.contains(&format!("build held (fault: {said})")),
        "{log}"
    );
}

#[test]
fn a_named_run_ends_when_only_its_cards_engine_is_at_a_ceiling() {
    let rig = Rig::new();
    rig.two_engines();
    rig.used("claude:other", 95);
    let state = rig.basic(vec![lane("build", &["plain-1", "named-1"], 2, 0)]);
    let api = StandIn::start(move |req, _| {
        if let Some(card) = read_of(req) {
            return view(card, model(card));
        }
        match req.path.as_str() {
            "/health" => named::health("0.2.11"),
            BOARD => named::live(json!([
                named::card("plain-1", "build"),
                named::card("named-1", "build")
            ])),
            _ => state.answer(req),
        }
    });
    let runner = rig.run_with_args(rig.cmd(&api), "1", &["--card", "named-1"]);
    let log = text(&runner.finish()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    assert!(
        log.contains("named-1 held by claude:other weekly gauge: 95%"),
        "{log}"
    );
}
