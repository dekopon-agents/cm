use super::repositories::{reply, settings, target};
use super::*;

impl Api {
    fn event(&mut self, event: Value) {
        self.events.push(json!({
            "seq": self.events.len() + 1, "at": self.events[0]["at"],
            "actor": "t", "verb": event["verb"], "event": event,
        }));
    }

    fn submit(&mut self, card: &str, generation: u64) {
        self.event(json!({
            "verb": "submit", "card": card, "generation": generation,
            "revision": {"kind": "commit", "commit": self.base}, "adopts": [],
        }));
    }

    fn verdict(&mut self, gate_card: &str, verdict: &str, count: usize) {
        self.event(json!({
            "verb": "verdict", "card": gate_card, "generation": 1, "verdict": verdict,
            "findings": vec![json!({"row": "new", "text": "finding"}); count],
        }));
    }

    fn fixes(&mut self, card: &str, gate: &str, first: usize, second: usize) {
        self.submit(card, 1);
        self.verdict(&format!("{card}~{gate}~1"), "fix", first);
        self.submit(card, 2);
        self.verdict(&format!("{card}~{gate}~2"), "fix", second);
    }
}

fn note_reply(card: &str) -> (u16, String) {
    (
        200,
        json!({"repeated": false, "receipt": {"kind": "noted", "card": card}, "opened": []})
            .to_string(),
    )
}

fn warnings(stderr: &str) -> Vec<&str> {
    messages(stderr)
        .filter(|line| line.contains("reviews are not narrowing"))
        .collect()
}

fn harness_marker(root: &Path, launch: &str) -> PathBuf {
    root.join(launch).join("harness-started")
}

fn claim_for(api: &StandIn, card: &str) -> Request {
    requests(api, "/claims")
        .into_iter()
        .find(|req| req.json()["card"] == card)
        .unwrap()
}

fn assert_shared_events_read(api: &StandIn, expected_starts: usize) {
    // A worker exit can wake another pass before we stop the loop.
    let mut pass = 0;
    let mut reads = 0;
    let mut starts = 0;
    for req in api.requests() {
        if req.path == DEMAND {
            pass += 1;
            reads = 0;
        } else if events_read(&req) {
            assert!(pass > 0, "events read before demand");
            reads += 1;
            assert_eq!(reads, 1, "events reads on pass {pass}");
        } else if req.path.ends_with("/starts") {
            assert_eq!(pass, 1, "expected all starts on the first pass");
            assert_eq!(reads, 1, "events reads before start");
            starts += 1;
        }
    }
    assert_eq!(starts, expected_starts);
}

#[test]
fn a_mapped_work_card_gets_its_review_note_before_the_harness() {
    let rig = Rig::new();
    let work = repository(
        &rig.path("mapped"),
        &[("source", "from the mapped origin\n")],
    );
    let origin = rig.path("mapped/origin.git");
    settings(&rig, &format!("\"a/mapped\" = {origin:?}"));
    tool(
        &rig.path("bin"),
        "harness",
        &format!("touch harness-started\n{HARNESS}"),
    );

    let card = "card-1";
    let mut api = rig.basic(vec![lane("build", &[card], 1, 0)]);
    api.fixes(card, "review-a", 2, 3);
    let mut target = target(card, "a/mapped");
    target["base"] = json!({"from": "preflight", "commit": sh(&work, &["rev-parse", "HEAD"])});
    let reply = reply(card, "work", Some(target), None);
    let root = rig.path("trees.noindex/build");
    let launch = RefCell::new(None::<String>);
    let standin = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let body = req.json();
            let id = body["launch"].as_str().unwrap();
            assert!(!root.join(id).exists());
            launch.replace(Some(id.to_owned()));
            return (200, reply.to_string());
        }
        if req.path.ends_with("/notes") {
            let launch = launch.borrow();
            let id = launch.as_deref().unwrap();
            assert_eq!(
                fs::read_to_string(root.join(id).join("source")).unwrap(),
                "from the mapped origin\n"
            );
            assert!(!harness_marker(&root, id).exists());
            return note_reply(card);
        }
        api.answer(req)
    });
    let runner = rig.run(&standin, "60");
    calls(&standin, "/asks", 1);
    runner.stop();

    assert_eq!(requests(&standin, "/claims").len(), 1);
    let claim = claim_for(&standin, card).json();
    assert!(claim.get("base").is_none(), "{claim}");
    let launch = claim["launch"].as_str().unwrap();
    let root = rig.path("trees.noindex/build");
    let clone = root.join(launch);
    assert_eq!(
        sh(&clone, &["remote", "get-url", "origin"]),
        origin.to_str().unwrap()
    );
    assert!(harness_marker(&root, launch).is_file());

    let notes = requests(&standin, "/notes");
    assert_eq!(notes.len(), 1);
    let note = &notes[0];
    assert_eq!(note.method, "POST");
    assert!(note.path.ends_with("/claim-card-1/notes"));
    assert_eq!(
        note.json(),
        json!({"note": "card-1: round 2 reviews are not narrowing: review-a 2, 3"})
    );
    let token = fs::read_to_string(rig.path("tokens/demo/build.jwt")).unwrap();
    let authorization = format!("Bearer {}", token.trim());
    assert!(note.header("authorization") == Some(authorization.as_str()));
}

#[test]
fn only_non_narrowing_reviews_warn_and_note_before_the_harness() {
    assert_quiet_reviews();
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "harness",
        &format!("touch harness-started\n{HARNESS}"),
    );
    let mut api = rig.basic(vec![lane("build", &["equal", "growing"], 2, 0)]);
    api.fixes("equal", "review-a", 2, 2);
    api.submit("growing", 1);
    api.verdict("GROWING~REVIEW-B~1", "fix", 1);
    api.verdict("growing~review-a~1", "fix", 2);
    api.submit("GROWING", 2);
    api.verdict("growing~review-b~2", "accept", 9);
    api.verdict("growing~review-a~2", "fix", 3);
    api.submit("growing", 3);
    api.verdict("growing~review-b~3", "fix", 4);
    let root = rig.path("trees.noindex/build");
    let launches = RefCell::new(BTreeMap::new());
    let standin = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let body = req.json();
            launches.borrow_mut().insert(
                body["card"].as_str().unwrap().to_owned(),
                body["launch"].as_str().unwrap().to_owned(),
            );
        }
        if req.path.ends_with("/notes") {
            let card = req
                .path
                .split('/')
                .nth(5)
                .unwrap()
                .strip_prefix("claim-")
                .unwrap();
            assert!(!harness_marker(&root, &launches.borrow()[card]).exists());
            return note_reply(card);
        }
        api.answer(req)
    });
    let runner = rig.run(&standin, "60");
    calls(&standin, "/asks", 2);
    let out = runner.stop();
    let expected = [
        (
            "equal",
            "equal: round 2 reviews are not narrowing: review-a 2, 2",
        ),
        (
            "growing",
            "growing: round 3 reviews are not narrowing: review-a 2, 3; review-b 1, 4",
        ),
    ];
    let stderr = text(&out).1;
    for (card, line) in expected {
        logging::has(&stderr, &[" WARN ", &format!("card={card:?}"), line]);
    }
    assert_eq!(warnings(&stderr), expected.map(|(_, line)| line));
    assert_shared_events_read(&standin, expected.len());
    let notes = requests(&standin, "/notes");
    assert_eq!(notes.len(), 2);
    for (card, line) in expected {
        let claim = claim_for(&standin, card);
        rig.assert_worker(&claim, "build", card, "model-a high", "none");
        let note = notes
            .iter()
            .find(|req| req.path.ends_with(&format!("/claim-{card}/notes")))
            .unwrap();
        assert_eq!(note.method, "POST");
        assert_eq!(note.json(), json!({"note": line}));
        assert_eq!(note.header("authorization"), claim.header("authorization"));
    }
}

fn assert_quiet_reviews() {
    let rig = Rig::new();
    let cards = ["narrow", "first", "accepted", "mixed", "ship", "nested"];
    let mut api = rig.basic(vec![lane("build", &cards, 6, 0)]);
    api.fixes("narrow", "review-a", 3, 1);
    api.submit("first", 1);
    api.verdict("first~review-a~1", "fix", 3);
    api.submit("accepted", 1);
    api.verdict("accepted~review-a~1", "accept", 1);
    api.submit("accepted", 2);
    api.verdict("accepted~review-a~2", "accept", 4);
    api.fixes("mixed", "review-a", 2, 2);
    api.submit("mixed", 3);
    api.verdict("mixed~review-a~3", "accept", 5);
    api.verdict("mixed~review-b~3", "fix", 1);
    api.fixes("ship", "ship", 1, 1);
    for n in 1..=2 {
        api.verdict(&format!("ship~check~{n}"), "fix", 1);
    }
    api.submit("nested", 1);
    api.submit("nested", 2);
    for n in 1..=2 {
        api.verdict(&format!("nested~bug~1~review-a~{n}"), "fix", 2);
        api.verdict(&format!("nested-extra~review-a~{n}"), "fix", 2);
        api.verdict(&format!("nested~pre~{n}"), "fix", 2);
    }
    let standin = api.serve();
    let runner = rig.run(&standin, "60");
    calls(&standin, "/asks", cards.len());
    let out = runner.stop();
    assert!(warnings(&text(&out).1).is_empty());
    assert!(requests(&standin, "/notes").is_empty());
    assert_shared_events_read(&standin, cards.len());
    for card in cards {
        rig.assert_worker(
            &claim_for(&standin, card),
            "build",
            card,
            "model-a high",
            "none",
        );
    }
}

#[test]
fn a_ship_conflict_restarts_review_warnings_for_its_card() {
    let rig = Rig::new();
    rig.configure(&[("merge", "codex-exec", "model-a", "high")]);
    rig.settings(&format!(
        "{}{}\n[repositories]\n",
        default_harnesses(),
        rig.lane_settings("merge", "")
    ));
    let cards = ["first", "second"];
    let mut api = rig.basic(vec![lane("merge", &cards, 2, 0)]);
    let work = rig.path("work");
    for card in cards {
        sh(
            &work,
            &[
                "push",
                "-q",
                "origin",
                &format!("HEAD:refs/heads/card/demo/{card}"),
            ],
        );
        api.submit(card, 1);
        api.verdict(&format!("{card}~review-a~1"), "fix", 1);
        api.submit(card, 2);
        api.verdict(&format!("{card}~review-a~2"), "accept", 0);
        api.verdict(&format!("{card}~SHIP~2"), "conflict", 0);
        api.submit(card, 3);
        api.verdict(&format!("{card}~review-a~3"), "fix", 1);
    }
    api.submit("second", 4);
    api.verdict("second~review-a~4", "accept", 0);
    api.verdict("second~ship~4", "conflict", 0);
    api.submit("second", 5);
    api.verdict("second~review-a~5", "fix", 1);
    api.verdict("other~ship~1", "conflict", 0);
    api.submit("second", 6);
    api.verdict("second~review-a~6", "fix", 2);

    let standin = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let body = req.json();
            let card = body["card"].as_str().unwrap();
            let mut target = target(card, "o/r");
            target["base"] = json!({"from": "accepted", "commit": api.base});
            return (200, reply(card, "work", Some(target), None).to_string());
        }
        api.answer(req)
    });
    let once = rig
        .cmd(&standin)
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    assert!(once.status.success(), "{:?}", text(&once));
    let runner = rig.run(&standin, "60");
    calls(&standin, "/asks", 2);
    let out = runner.stop();
    for pass in [once, out] {
        assert_eq!(
            warnings(&text(&pass).1),
            ["second: round 2 reviews are not narrowing: review-a 1, 2"]
        );
    }
    assert!(requests(&standin, "/notes").is_empty());
}

#[test]
fn the_note_belongs_to_the_requested_work_card() {
    let rig = Rig::new();
    let cards = ["parent", "case-match"];
    let mut api = rig.basic(vec![lane("build", &cards, 2, 0)]);
    for card in cards {
        api.fixes(card, "review-a", 2, 3);
    }
    let standin = StandIn::start(move |req, _| {
        if req.path.ends_with("/claims") {
            let mut reply = claimed(req, &api.base);
            reply["card"] = match reply["card"].as_str().unwrap() {
                "parent" => json!("parent~child"),
                "case-match" => json!("CASE-MATCH"),
                card => panic!("unexpected card {card}"),
            };
            return (200, reply.to_string());
        }
        if req.path.ends_with("/notes") {
            return note_reply("CASE-MATCH");
        }
        api.answer(req)
    });
    let runner = rig.run(&standin, "60");
    calls(&standin, "/asks", 2);
    let out = runner.stop();
    assert_eq!(warnings(&text(&out).1).len(), 2);
    for card in cards {
        rig.assert_worker(
            &claim_for(&standin, card),
            "build",
            card,
            "model-a high",
            "none",
        );
    }
    let notes = requests(&standin, "/notes");
    assert_eq!(notes.len(), 1);
    assert!(notes[0].path.ends_with("/claim-case-match/notes"));
    assert_eq!(
        notes[0].json(),
        json!({"note": "case-match: round 2 reviews are not narrowing: review-a 2, 3"})
    );
}

#[test]
fn note_failures_are_logged_once_and_the_worker_runs() {
    let rig = Rig::new();
    let cases = [
        ("refused", "refused wrong_scope: note denied"),
        (
            "unavailable",
            "the API failed: HTTP status server error (503 Service Unavailable)",
        ),
        ("unanswered", "the API did not answer:"),
    ];
    let cards = cases.map(|(card, _)| card);
    let mut api = rig.basic(vec![lane("build", &cards, 3, 0)]);
    for card in cards {
        api.fixes(card, "review-a", 2, 3);
    }
    let standin = StandIn::start_with(move |req, _| {
        match req
            .path
            .rsplit('/')
            .nth(1)
            .filter(|_| req.path.ends_with("/notes"))
        {
            Some("claim-refused") => Reply::Answer(403, problem("wrong_scope", "note denied")),
            Some("claim-unavailable") => Reply::Answer(503, "<html>unavailable</html>".to_owned()),
            Some("claim-unanswered") => Reply::Disconnect,
            _ => api.answer(req).into(),
        }
    });
    let runner = rig.run(&standin, "60");
    calls(&standin, "/asks", cards.len());
    let out = runner.stop();
    assert_eq!(warnings(&text(&out).1).len(), cards.len());
    assert_eq!(requests(&standin, "/notes").len(), cards.len());
    for (card, error) in cases {
        let claim = claim_for(&standin, card);
        rig.assert_worker(&claim, "build", card, "model-a high", "none");
        let launch = claim.json()["launch"].as_str().unwrap().to_owned();
        let log = fs::read_to_string(rig.path(&format!("logs/build/{launch}.log"))).unwrap();
        let failure = format!("cm work: {card}: could not leave review note: {error}");
        let failure = log.find(&failure).unwrap_or_else(|| panic!("{log}"));
        assert!(failure < log.find("stderr from harness").unwrap(), "{log}");
        let notes = requests(&standin, &format!("/claim-{card}/notes"));
        assert_eq!(notes.len(), 1);
    }
}

#[test]
fn a_released_round_warns_again_and_notes_follow_the_events() {
    for (stored, loses_reply) in [(true, false), (true, true), (false, true)] {
        let rig = Rig::new();
        tool(&rig.path("bin"), "harness", "touch harness-started\nexit 1");
        let mut api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
        api.fixes("card-1", "review-a", 2, 3);
        if stored && loses_reply {
            api.verdict("card-1~review-b~1", "fix", 1);
        }
        let api = RefCell::new(api);
        let releases = Cell::new(0);
        let standin = StandIn::start_with(move |req, _| {
            let mut api = api.borrow_mut();
            let starts = api.starts.borrow().get("build").map_or(0, BTreeSet::len);
            let released = releases.get();
            if req.path == DEMAND && starts == released && released < 3 {
                return Reply::Answer(200, api.demand.to_string());
            }
            if req.path.ends_with("/notes") {
                if released != 0 || stored {
                    api.event(
                        json!({"verb": "note", "card": "CARD-1", "generation": released + 3,
                        "note": req.json()["note"]}),
                    );
                }
                if released == 0 && loses_reply {
                    return Reply::Disconnect;
                }
                return note_reply("card-1").into();
            }
            if req.path.ends_with("/claims") {
                let mut claim = claimed(req, &api.base);
                claim["claim"] = json!(format!("claim-attempt-{starts}"));
                claim["generation"] = json!(starts + 2);
                return Reply::Answer(200, claim.to_string());
            }
            if req.path.ends_with("/release") {
                releases.set(released + 1);
                if released == 0 && stored && loses_reply {
                    api.verdict("card-1~review-b~2", "fix", 1);
                }
                if released == 1 {
                    api.submit("card-1", 4);
                    api.verdict("card-1~review-a~3", "fix", 3);
                    if stored && loses_reply {
                        api.verdict("card-1~review-b~3", "accept", 4);
                    }
                }
                return Reply::Answer(200, json!({
                    "repeated": false, "receipt": {"kind": "released", "card": "card-1"}, "opened": []
                }).to_string());
            }
            api.answer(req).into()
        });
        let runner = rig.run(&standin, "1");
        // Each release makes the next start possible, so give each attempt its own wait.
        calls(&standin, "/release", 1);
        calls(&standin, "/release", 2);
        let releases = calls(&standin, "/release", 3);
        let out = runner.stop();
        let round_two = "card-1: round 2 reviews are not narrowing: review-a 2, 3";
        let round_three = "card-1: round 3 reviews are not narrowing: review-a 3, 3";
        let second_start = if stored && loses_reply {
            "card-1: round 2 reviews are not narrowing: review-a 2, 3; review-b 1, 1"
        } else {
            round_two
        };
        assert_eq!(
            warnings(&text(&out).1),
            [round_two, second_start, round_three]
        );
        let claims = requests(&standin, "/claims");
        assert_eq!(claims.len(), 3);
        for (claim, release) in claims.iter().zip(releases) {
            let launch = claim.json()["launch"].as_str().unwrap().to_owned();
            assert!(harness_marker(&rig.path("trees.noindex/build"), &launch).exists());
            assert!(
                release.json()["reason"]
                    .as_str()
                    .unwrap()
                    .contains("builder's command failed")
            );
        }
        assert_eq!(
            requests(&standin, "/notes").len(),
            if stored { 2 } else { 3 }
        );
        for (attempt, expected) in [
            (1, Some(round_two)),
            (2, (!stored).then_some(round_two)),
            (3, Some(round_three)),
        ] {
            let notes = requests(&standin, &format!("/claim-attempt-{attempt}/notes"));
            assert_eq!(notes.len(), usize::from(expected.is_some()));
            if let Some(line) = expected {
                assert_eq!(notes[0].json(), json!({"note": line}));
            }
        }
    }
}

#[test]
fn once_warns_on_stderr_only_for_counted_cards_and_writes_no_note() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane(
        "build",
        &["pending", "counted", "overflow"],
        2,
        1,
    )]);
    for card in ["pending", "counted", "overflow"] {
        api.fixes(card, "review-a", 2, 3);
    }
    // Bug remedies use submit events as well, but their submission has a result.
    api.demand["lanes"][0] = lane(
        "build",
        &["pending", "counted", "counted~bug~1", "overflow"],
        3,
        1,
    );
    api.fixes("counted~bug~1", "review-a", 2, 3);
    for event in &mut api.events {
        if event["verb"] == "submit" && event["event"]["card"] == "counted~bug~1" {
            event["event"]["result"] = json!("resume");
        }
    }
    let standin = api.serve();
    for (opts, expected) in [
        (&[][..], "build: start 2 for counted counted~bug~1\n"),
        (
            &["--json"][..],
            "{\"cards\":[\"counted\",\"counted~bug~1\"],\"lane\":\"build\",\"start\":2}\n",
        ),
    ] {
        let out = rig
            .cmd(&standin)
            .args(opts)
            .args(["run", "--once", "--no-ship"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            text(&out),
            (
                expected.to_owned(),
                "counted: round 2 reviews are not narrowing: review-a 2, 3\n".to_owned()
            )
        );
    }
    assert_eq!(requests(&standin, EVENTS).len(), 2);
    assert!(standin.requests().iter().all(|req| req.method == "GET"));
}
