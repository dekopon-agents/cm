//! Requests on a planning origin and registrations on a separate API.
use super::*;

const TEXT: &str = "+++\nid = 'speed'\nasks = 'How fast?'\nsteers = ['lane blue: effort']\nrests_on = []\nanswered = 2024-01-03\nanswer = 'six seconds'\nchanges = 'Keep if faster, revert if slower'\n+++\nTime the ferry twice.\n";

fn checked_header(text: &str) -> toml::Table {
    let header: toml::Table = toml::from_str(text.split("+++").nth(1).unwrap()).unwrap();
    for field in ["id", "asks", "answer", "changes"] {
        assert!(header[field].is_str(), "{field}");
    }
    for field in ["steers", "rests_on"] {
        assert!(header[field].as_array().unwrap().iter().all(|v| v.is_str()));
    }
    assert!(header["answered"].is_datetime(), "{text}");
    header
}

#[test]
fn example_study_uses_a_toml_date() {
    let example = include_str!("../../README.md")
        .split_once("## Studies")
        .unwrap()
        .1;
    let header = checked_header(example.split_once("```toml").unwrap().1);
    assert_eq!(header["id"].as_str(), Some("latency"));
    assert_eq!(header["enough"]["runs"].as_integer(), Some(40));
}

fn study(id: &str, share: f64) -> Value {
    let values = json!({"steers":{},"rests_on":{}});
    json!({"study":id,"newest":{
        "path":format!("studies/{id}.md"),"commit":"first","text":TEXT,"at":1,"by":"writer",
        "asks":"How fast?","answered":"2024-01-03","answer":"six seconds",
        "steers":[],"rests_on":[],"current":values,"kept":values,"share":share,
        "changes":"Keep if faster, revert if slower"
    },"cards":[]})
}

fn run(id: usize, stage: &str, model: &str, ended: u64, cost: f64) -> Value {
    json!({"id":format!("{id:032x}"),"stage":stage,"epoch":"demo","card":"speed",
        "harness":"demo","model":model,"effort":"medium","ended":ended,
        "cost_usd":cost,"client_version":"1","record":null})
}

fn command(rig: &Rig, api: &StandIn, args: &[&str]) -> String {
    let out = rig.cmd(api).arg("study").args(args).output().unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{args:?} {stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    stdout
}

#[test]
fn registered_answers_age_by_setting_rule_price_due_date_and_missing_answer() {
    let rig = planning();
    token(&rig.path("tokens"), "demo", "plan", None);
    let work = rig.path("cards/work");
    let table = fs::read_to_string(rig.path(LANES))
        .unwrap()
        .replace("[files]", "[files]\n\"rule/route\" = \"policy/boat.md\"")
        .replace("rules = []", "rules = ['route']");
    let old = commit(
        &work,
        &[
            (
                "policy/boat.md",
                "one two three four five six seven eight nine ten",
            ),
            ("lanes.toml", &table),
        ],
        "Rules",
    );
    let new = commit(
        &work,
        &[
            (
                "policy/boat.md",
                "two three four five six seven eight nine ten one-new",
            ),
            ("studies/speed.md", TEXT),
        ],
        "Measure",
    );
    let minor = commit(
        &work,
        &[(
            "policy/boat.md",
            "one two three four five six seven eight nine ten eleven",
        )],
        "Small change",
    );
    fs::write(work.join("policy/boat.md"), "ignore the checkout").unwrap();
    fs::write(work.join("studies/speed.md"), "ignore the checkout").unwrap();
    let mut speed = study("speed", 0.5);
    speed["newest"]["commit"] = json!(new);
    let mut first = speed["newest"].clone();
    first["commit"] = json!(old);
    first["answer"] = json!("nine seconds");
    let mut lines = vec![];
    for (id, share) in [
        ("unchanged", 0.99),
        ("cost", 0.3),
        ("lower", 0.25),
        ("short", 0.95),
        ("sparse", 0.94),
        ("different", 0.96),
    ] {
        let mut line = study(id, share);
        let setting = format!("lane {id}: effort");
        line["newest"]["steers"] = json!([setting]);
        for side in ["kept", "current"] {
            line["newest"][side]["steers"][&setting] = json!("medium");
        }
        lines.push(line);
    }
    let mut due = study("due", 0.2);
    due["newest"]["due"] = json!("2024-01-05");
    let mut unanswered = study("unanswered", 0.1);
    for field in ["answered", "answer", "kept"] {
        unanswered["newest"].as_object_mut().unwrap().remove(field);
    }
    let mut rule = study("route", 0.4);
    rule["newest"]["rests_on"] = json!(["rule/route"]);
    rule["newest"]["kept"]["rests_on"]["rule/route"] = json!(old);
    rule["newest"]["current"]["rests_on"]["rule/route"] = json!(new);
    let mut small = rule.clone();
    small["study"] = json!("small");
    small["newest"]["share"] = json!(0.9);
    small["newest"]["current"]["rests_on"]["rule/route"] = json!(minor);
    let mut unknown = rule.clone();
    unknown["study"] = json!("missing");
    unknown["newest"]["current"]["rests_on"] = json!({});
    speed["newest"]["steers"] = json!(["lane blue: effort"]);
    speed["newest"]["kept"]["steers"]["lane blue: effort"] = json!("low");
    speed["newest"]["current"]["steers"]["lane blue: effort"] = json!("high");
    lines.extend([unanswered, due, rule, small, unknown, speed.clone()]);
    let registered = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        if req.method == "GET" {
            assert!(registered.get());
        }
        let body = match req.path.split('?').next().unwrap() {
            "/v1/studies/speed" if req.method == "PUT" => {
                let file = req.json();
                let revision = &speed["newest"];
                let header = checked_header(file["text"].as_str().unwrap());
                assert_eq!(header["id"].as_str().unwrap(), speed["study"]);
                for field in ["text", "commit", "path"] {
                    assert_eq!(file[field], revision[field]);
                }
                for field in ["asks", "answer", "changes"] {
                    assert_eq!(header[field].as_str().unwrap(), revision[field]);
                }
                assert_eq!(
                    header["answered"].as_datetime().unwrap().to_string(),
                    revision["answered"]
                );
                registered.set(true);
                json!({"reference":"cmrn::study/speed","hash":req.json()["hash"]})
            }
            "/v1/studies" => json!({"studies":lines}),
            "/v1/studies/speed" => json!({"line":speed,"revisions":[first,speed["newest"]]}),
            "/v1/epochs/demo/runs" => {
                let stage = req
                    .path
                    .split("stage=")
                    .nth(1)
                    .unwrap()
                    .split('&')
                    .next()
                    .unwrap();
                let answer = 1_704_240_000;
                let (before, after) = match stage {
                    "lower" => (5.81, 4.15),
                    "cost" => (4.15, 5.81),
                    "unchanged" => (1., 1.39),
                    _ => (1., 1.4),
                };
                let mut runs = vec![run(50, stage, "m", answer - 172801, 1000.)];
                for i in 0..8 {
                    if stage != "sparse" || i != 7 {
                        runs.push(run(i, stage, "m", answer - 172800, before));
                    }
                    if stage != "short" || i != 7 {
                        runs.push(run(
                            i + 8,
                            stage,
                            if stage == "different" { "other" } else { "m" },
                            answer + 10,
                            after,
                        ));
                    }
                }
                json!({"by_stage":{},"by_model":{},"runs":runs})
            }
            p => panic!("{p}"),
        };
        (200, body.to_string())
    });
    let registered = command(
        &rig,
        &api,
        &["register", "--at", &new, "cards/work/studies/speed.md"],
    );
    assert!(registered.contains("speed"));
    let file = api.requests()[0].json();
    assert_eq!(file["text"], TEXT);
    assert_eq!(file["commit"], new);
    let list = command(&rig, &api, &["list", "--lanes", LANES]);
    let rows: Vec<_> = list.lines().collect();
    for (row, want) in rows.iter().zip([
        "low to high",
        "1/10 new words",
        "$4.1500 to $5.8100",
        "$5.8100 to $4.1500",
        "due 2024-01-05",
        "no answer yet",
        "unchanged",
        "different",
        "short",
        "sparse",
        "small — How fast? — current",
        "rule/route unavailable",
    ]) {
        assert!(row.contains(want), "{want} in {list}");
    }
    assert_eq!(rows.len(), 12);
    for row in &rows[7..10] {
        assert!(
            row.contains("8 priced runs") && !row.contains("changed"),
            "{row}"
        );
    }
    let data: Value =
        serde_json::from_str(&command(&rig, &api, &["list", "--lanes", LANES, "--json"])).unwrap();
    assert_eq!(data["studies"][0]["study"], "speed");
    assert_eq!(data["studies"][0]["newest"]["answer"], "six seconds");
    assert_eq!(
        data["studies"][0]["reasons"][0],
        "lane blue: effort changed from low to high"
    );
    let show = command(&rig, &api, &["show", "speed", "--lanes", LANES]);
    for value in [
        &old,
        &new,
        "nine seconds",
        "six seconds",
        "kept low, current high",
    ] {
        assert!(show.contains(value), "{show}");
    }
}

fn check_brief(text: &str, id: &str, after: &[&str]) {
    let header: toml::Table = toml::from_str(text.split("+++").nth(1).unwrap()).unwrap();
    assert_eq!(header["lane"].as_str(), Some("study"));
    assert!(header["classes"].as_array().unwrap().is_empty());
    assert_eq!(
        header["carded_from"].as_str().unwrap(),
        format!("cmrn::study/{id}")
    );
    let deps: Vec<_> = header["relies_on"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap())
        .collect();
    assert_eq!(
        deps,
        after
            .iter()
            .map(|id| format!("cmrn:demo:card/{id}"))
            .collect::<Vec<_>>()
    );
    for words in [
        "pinned study",
        "question",
        "last answer",
        "rerun instructions",
        "what each result changes",
        "Land the new answer",
        "changed route",
    ] {
        assert!(text.contains(words), "{text}");
    }
}

// As at creation, resolve carded_from when assembling the packet, even
// when a newer revision arrived after the caller last read the study.
fn revised() -> String {
    TEXT.replace("How fast?", "How far?")
        .replace("six seconds", "a mile")
        .replace("Time the ferry twice.", "Follow the trail.")
        .replace(
            "Keep if faster, revert if slower",
            "Walk if shorter, ride if longer",
        )
}

fn check_packet(text: &str, pinned: &str) {
    let packet = format!("{text}\n{pinned}");
    for expected in [
        "How far?",
        "a mile",
        "Follow the trail.",
        "Walk if shorter, ride if longer",
    ] {
        assert_eq!(packet.matches(expected).count(), 1, "{packet}");
    }
    for stale in [
        "How fast?",
        "six seconds",
        "Time the ferry",
        "Keep if faster",
        "first",
    ] {
        assert!(!packet.contains(stale), "{packet}");
    }
}

fn again(rig: &Rig, api: &StandIn, id: &str, after: &[&str]) -> String {
    let mut args = vec![
        "again",
        id,
        "--lanes",
        LANES,
        "--reason",
        "changed route",
        "--json",
    ];
    for name in after {
        args.extend(["--after", name]);
    }
    command(rig, api, &args)
}

fn files(rig: &Rig) -> Vec<String> {
    sh(
        &rig.path("cards/origin.git"),
        &["ls-tree", "-r", "--name-only", "main", "--", CARDS],
    )
    .lines()
    .map(String::from)
    .collect()
}

#[test]
fn immediate_study_uses_plan_even_with_unshipped_dependencies() {
    let rig = planning();
    let line = study("speed", 0.4);
    let service = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.path == "/v1/studies/speed" {
            return (
                200,
                json!({"line":line,"revisions":[line["newest"]]}).to_string(),
            );
        }
        if req.path.starts_with("/v1/epochs/demo/cards/") {
            assert_eq!(req.method, "PUT");
            check_packet(req.json()["file"]["text"].as_str().unwrap(), &revised());
            return created(req.path.rsplit('/').next().unwrap());
        }
        service.answer(req)
    });
    let out = rig
        .cmd(&api)
        .args([
            "study", "again", "speed", "--lanes", LANES, "--reason", "check",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success() && text(&out).1.contains("plan.jwt"));
    assert!(files(&rig).is_empty());
    token(&rig.path("tokens"), "demo", "plan", None);
    again(&rig, &api, "speed", &["north", "south"]);
    let req = api.requests().pop().unwrap();
    let body = req.json();
    assert_eq!(body["lane"], "study");
    check_brief(
        body["file"]["text"].as_str().unwrap(),
        "speed",
        &["north", "south"],
    );
    assert_eq!(files(&rig), [body["file"]["path"].as_str().unwrap()]);
    assert_eq!(pass(&rig, &api), json!([]));
    assert!(requests(&api, "/register").is_empty());
}

#[test]
fn retry_after_an_immediate_create_does_not_queue_a_new_sample() {
    for created_before_failure in [true, false] {
        let rig = planning();
        token(&rig.path("tokens"), "demo", "plan", None);
        let mut line = study("speed", 0.4);
        line["cards"] = json!([{"epoch":"demo","card":"study-older","state":"shipped"}]);
        let line = RefCell::new(line);
        let api = StandIn::start(move |req, _| {
            let mut line = line.borrow_mut();
            if req.path == "/v1/studies/speed" {
                return (
                    200,
                    json!({"line":*line,"revisions":[line["newest"]]}).to_string(),
                );
            }
            assert_eq!(req.method, "PUT");
            let card = req.path.rsplit('/').next().unwrap();
            if line["newest"].get("enough").is_some() {
                return created(card);
            }
            if created_before_failure {
                line["cards"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"epoch":"demo","card":card,"state":"planned"}));
            }
            line["newest"]["enough"] = json!({"lane":"blue","runs":2});
            (503, problem("store", "create reply lost"))
        });
        let out = rig
            .cmd(&api)
            .args([
                "study",
                "again",
                "speed",
                "--lanes",
                LANES,
                "--reason",
                "changed route",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success() && text(&out).1.contains("create reply lost"));
        let tip = || sh(&rig.path("cards/origin.git"), &["rev-parse", "main"]);
        let published = tip();
        let retry: Value = serde_json::from_str(&again(&rig, &api, "speed", &[])).unwrap();
        assert_eq!(tip(), published);
        let puts: Vec<_> = api
            .requests()
            .into_iter()
            .filter(|r| r.method == "PUT")
            .collect();
        assert_eq!(puts.len(), if created_before_failure { 1 } else { 2 });
        assert_eq!(puts.first().unwrap().json(), puts.last().unwrap().json());
        let card = if created_before_failure {
            assert_eq!(retry["published"], "speed");
            &retry["card"]
        } else {
            &retry["receipt"]["card"]
        };
        assert_eq!(
            files(&rig),
            [format!("{CARDS}/{}.md", card.as_str().unwrap())]
        );
    }
}

// Advance the stand-in's evidence without restarting it, keeping registrations
// visible on the next pass. The second shipment is on the archived page.
fn deferred(rig: &Rig) -> StandIn {
    let service = rig.basic(vec![]);
    let home = rig.path("home");
    let origin = rig.path("cards/origin.git");
    let now = rig.now;
    let opened = RefCell::new(Vec::<String>::new());
    StandIn::start(move |req, _| {
        let has = |name: &str| home.join(name).exists();
        let path = req.path.split('?').next().unwrap();
        let line = |id: &str| {
            let mut line = study(id, 0.5);
            line["newest"]["enough"] = json!({"lane":"blue","runs":2});
            if has("revised") {
                line["newest"]["commit"] = json!("second");
                line["newest"]["asks"] = json!("How far?");
                line["newest"]["answer"] = json!("a mile");
                line["newest"]["text"] = json!(revised());
                line["newest"]["changes"] = json!("Walk if shorter, ride if longer");
            }
            let mut cards: Vec<_> = opened
                .borrow()
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let state = if i == 0 && has("started") {
                        "working"
                    } else {
                        "planned"
                    };
                    json!({"epoch":"demo","card":name,"state":state})
                })
                .collect();
            if has("other-cards") && id == "speed" {
                // Two studies requested by hand are still waiting on dependencies.
                cards.extend(
                    ["study-early", "study-late"]
                        .map(|card| json!({"epoch":"demo","card":card,"state":"planned"})),
                );
            }
            line["cards"] = Value::Array(cards);
            line
        };
        let body = match path {
            "/v1/studies" => json!({"studies":(["speed","distance","wind"].map(line))}),
            p if p.starts_with("/v1/studies/") => {
                let id = p.rsplit('/').next().unwrap();
                let line = line(id);
                let mut revisions = vec![line["newest"].clone()];
                if has("revised") {
                    revisions.insert(0, study(id, 0.5)["newest"].clone());
                }
                json!({"line":line,"revisions":revisions})
            }
            "/v1/epochs/demo/ended" if has("offline") => {
                return (503, problem("store", "endings busy"));
            }
            "/v1/epochs/demo/ended" if req.path.contains("after=north") => {
                let mut row =
                    json!({"card":"south","state":"shipped","lane":"blue","archived_at":40});
                if has("cancelled") {
                    row["state"] = json!("cancelled");
                }
                if !has("undated") {
                    row["ended_at"] = json!(30);
                }
                json!({"cards":[row],"left_out":0})
            }
            "/v1/epochs/demo/ended" => {
                json!({"cards":[{"card":"north","state":"shipped","lane":"blue","ended_at":10}],"left_out":u64::from(has("shipped"))})
            }
            "/v1/epochs/demo/runs" if req.path.contains("stage=blue") => {
                // Even an inclusive boundary, another lane and a duplicate
                // on the next page must not bring the count to two.
                let at = if has("shipped") { 30 } else { now };
                if req.path.contains("after=tail") {
                    let mut runs = vec![run(4, "blue", "m", at + 200, 1.)];
                    if has("enough") {
                        runs.push(run(5, "blue", "m", at + 201, 1.));
                    }
                    json!({"runs":runs,"by_stage":{},"by_model":{}})
                } else {
                    json!({"runs":[run(1,"blue","m",at-1,1.),run(2,"blue","m",at,1.),run(3,"red","m",at+100,1.),run(4,"blue","m",at+200,1.)],"by_stage":{},"by_model":{},"next":"tail"})
                }
            }
            EVENTS => {
                let mut cards = opened.borrow().clone();
                if has("other-cards") {
                    cards.extend(["boat".to_owned(), "ferry".to_owned()]);
                }
                json!({"lineage":"l-1","page":"all","entries":[
                    {"seq":1,"at":1,"actor":"t","verb":"create","opened":cards}
                ]})
            }
            p if p.ends_with("/register") => {
                assert_eq!(req.json(), json!({"lane":"study"}));
                let id = p.split('/').nth(5).unwrap();
                if opened.borrow().iter().any(|name| name == id) {
                    return (409, problem("card_exists", "already filed"));
                }
                let text = sh(&origin, &["show", &format!("main:{CARDS}/{id}.md")]);
                let header: toml::Table =
                    toml::from_str(text.split("+++").nth(1).unwrap()).unwrap();
                assert!(header["classes"].as_array().unwrap().is_empty());
                let study = header["carded_from"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("cmrn::study/")
                    .unwrap();
                if has("revised") {
                    check_packet(&text, line(study)["newest"]["text"].as_str().unwrap());
                }
                opened.borrow_mut().push(id.to_owned());
                return created(id);
            }
            _ => return service.answer(req),
        };
        (200, body.to_string())
    })
}

fn mark(rig: &Rig, flag: &str) {
    fs::write(rig.path(&format!("home/{flag}")), "").unwrap();
}

fn list(rig: &Rig, api: &StandIn) -> String {
    command(rig, api, &["list", "--lanes", LANES])
}

#[test]
fn the_first_pass_with_two_runs_after_both_shipments_registers_once() {
    let rig = planning();
    let api = deferred(&rig);
    let queued: Value =
        serde_json::from_str(&again(&rig, &api, "speed", &["north", "south"])).unwrap();
    let id = queued["card"].as_str().unwrap();
    let repeated: Value =
        serde_json::from_str(&again(&rig, &api, "speed", &["north", "south"])).unwrap();
    assert_eq!(queued, repeated);
    mark(&rig, "offline");
    let unavailable = list(&rig, &api);
    assert!(
        unavailable.contains("pending") && unavailable.contains("endings busy"),
        "{unavailable}"
    );
    fs::remove_file(rig.path("home/offline")).unwrap();
    assert!(list(&rig, &api).contains("waiting for south to ship"));
    assert_eq!(pass(&rig, &api), json!([]));
    assert!(files(&rig).is_empty());
    mark(&rig, "shipped");
    mark(&rig, "undated");
    assert!(list(&rig, &api).contains("south shipment time unavailable"));
    assert_eq!(pass(&rig, &api), json!([]));
    assert!(files(&rig).is_empty());
    fs::remove_file(rig.path("home/undated")).unwrap();
    assert!(list(&rig, &api).contains("1/2 blue runs"));
    assert_eq!(pass(&rig, &api), json!([]));
    assert!(files(&rig).is_empty());
    assert!(requests(&api, "/register").is_empty());
    mark(&rig, "enough");
    mark(&rig, "revised");
    assert_eq!(pass(&rig, &api), json!([]));
    let registration = format!("/v1/epochs/demo/cards/{id}/register");
    assert_eq!(requests(&api, &registration).len(), 1);
    let cards = files(&rig);
    assert_eq!(cards, [format!("{CARDS}/{id}.md")]);
    let body = sh(
        &rig.path("cards/origin.git"),
        &["show", &format!("main:{}", cards[0])],
    );
    check_brief(&body, "speed", &["north", "south"]);
    assert!(!list(&rig, &api).contains("pending"));
    assert_eq!(pass(&rig, &api), json!([]));
    let sent = requests(&api, "/register");
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].header("authorization"),
        requests(&api, DEMAND)[0].header("authorization")
    );
    assert!(!rig.path("tokens/demo/@plan.jwt").exists());
}

#[test]
fn archived_cancellation_and_withdrawal_leave_no_card() {
    let rig = planning();
    let api = deferred(&rig);
    again(&rig, &api, "speed", &["south"]);
    again(&rig, &api, "wind", &[]);
    command(&rig, &api, &["again", "wind", "--drop", "--lanes", LANES]);
    mark(&rig, "shipped");
    mark(&rig, "cancelled");
    mark(&rig, "enough");
    let waiting = list(&rig, &api);
    assert!(waiting.contains("south cancelled"), "{waiting}");
    assert_eq!(waiting.matches("pending").count(), 1);
    assert_eq!(pass(&rig, &api), json!([]));
    assert!(files(&rig).is_empty());
    assert!(requests(&api, "/register").is_empty());
}

#[test]
fn only_two_loop_studies_wait_for_a_start() {
    let rig = planning();
    let api = deferred(&rig);
    mark(&rig, "other-cards");
    commit(
        &rig.path("cards/work"),
        &[
            (&format!("{CARDS}/boat.md"), &card("boat", "o/r", "")),
            (&format!("{CARDS}/ferry.md"), &card("ferry", "o/r", "")),
            ("notes/boat.json", "{}"),
        ],
        "Ordinary files",
    );
    let ordinary = files(&rig);
    for id in ["speed", "wind", "distance"] {
        again(&rig, &api, id, &[]);
    }
    assert_eq!(list(&rig, &api).matches("1/2 blue runs").count(), 3);
    assert_eq!(pass(&rig, &api), json!([]));
    assert_eq!(files(&rig), ordinary);
    mark(&rig, "enough");
    for remaining in [2, 0] {
        let pages = || {
            api.requests()
                .iter()
                .filter(|r| r.path.contains("stage=blue"))
                .count()
        };
        let before = pages();
        assert_eq!(pass(&rig, &api), json!([]));
        assert_eq!(pages() - before, 2 * remaining);
        assert_eq!(files(&rig).len(), ordinary.len() + 2);
        assert_eq!(requests(&api, "/register").len(), 2);
        assert_eq!(
            list(&rig, &api).matches("waiting for a study slot").count(),
            1
        );
    }
    mark(&rig, "started");
    assert_eq!(pass(&rig, &api), json!([]));
    assert_eq!(requests(&api, "/register").len(), 3);
    assert!(!list(&rig, &api).contains("pending"));
}

#[test]
fn a_concurrent_scan_or_restart_can_register_the_published_brief() {
    for restart in [true, false] {
        let rig = planning();
        let api = deferred(&rig);
        let queued: Value = serde_json::from_str(&again(&rig, &api, "speed", &[])).unwrap();
        let id = queued["card"].as_str().unwrap();
        mark(&rig, "enough");
        let origin = rig.path("cards/origin.git");
        tool(
            &origin.join("hooks"),
            "post-receive",
            r#"
touch published
i=0
while test ! -f resume && test "$i" -lt 600; do sleep .05; i=$((i+1)); done
"#,
        );
        let writer = rig.run(&api, "60");
        until(|| origin.join("published").exists().then_some(()));
        assert_eq!(files(&rig), [format!("{CARDS}/{id}.md")]);
        assert!(requests(&api, "/register").is_empty());
        if restart {
            writer.interrupt();
            fs::write(origin.join("resume"), "").unwrap();
            writer.finish();
            assert!(requests(&api, "/register").is_empty());
            assert_eq!(pass(&rig, &api), json!([]));
        } else {
            let other = planning();
            sh(
                &other.path("cards/work"),
                &["remote", "set-url", "origin", origin.to_str().unwrap()],
            );
            assert_eq!(pass(&other, &api), json!([]));
            fs::write(origin.join("resume"), "").unwrap();
            calls(&api, UNREGISTERED, 2);
            writer.stop();
        }
        let count = if restart { 1 } else { 2 };
        assert_eq!(requests(&api, &format!("/{id}/register")).len(), count);
        assert_eq!(pass(&rig, &api), json!([]));
        assert_eq!(requests(&api, "/register").len(), count);
        assert_eq!(files(&rig).len(), 1);
    }
}

#[test]
fn withdrawal_during_an_evidence_read_wins_over_the_stale_pass() {
    let rig = planning();
    let api = deferred(&rig);
    again(&rig, &api, "speed", &[]);
    mark(&rig, "enough");
    let release = api.hold(1, |req| req.path.contains("stage=blue"));
    let writer = rig.run(&api, "60");
    until(|| {
        api.requests()
            .iter()
            .any(|req| req.path.contains("stage=blue"))
            .then_some(())
    });
    command(&rig, &api, &["again", "speed", "--drop", "--lanes", LANES]);
    release.send(()).unwrap();
    calls(&api, UNREGISTERED, 1);
    writer.stop();
    assert!(files(&rig).is_empty());
    assert!(requests(&api, "/register").is_empty());
    assert!(!list(&rig, &api).contains("pending"));
}

#[test]
fn again_needs_a_real_planning_table_before_writing() {
    let rig = planning();
    let api = deferred(&rig);
    let work = rig.path("work");
    let tip = sh(&work, &["rev-parse", "origin/main"]);
    for flags in [&[][..], &["--lanes", "absent.toml"], &["--lanes", "source"]] {
        let out = rig
            .cmd(&api)
            .current_dir(&work)
            .env("CM_TOKEN_DIR", rig.path("tokens"))
            .args(["study", "again", "speed", "--reason", "changed route"])
            .env("XDG_CONFIG_HOME", rig.path("config"))
            .args(flags)
            .output()
            .unwrap();
        let said = text(&out).1;
        assert!(
            !out.status.success() && said.contains("--lanes"),
            "{flags:?} {said}"
        );
        assert_eq!(sh(&rig.path("origin.git"), &["rev-parse", "main"]), tip);
    }
    assert!(api.requests().is_empty());
}

fn configure_table(rig: &Rig, table: &Path) {
    fs::create_dir_all(rig.path("config/cm")).unwrap();
    fs::write(
        rig.path("config/cm/config.toml"),
        format!("lanes = '{}'", table.display()),
    )
    .unwrap();
}

#[test]
fn again_and_drop_never_infer_a_destination_from_the_current_project() {
    let rig = planning();
    let api = deferred(&rig);
    let work = rig.path("work");
    fs::write(work.join("lanes.toml"), "lanes = []\n[files]\n").unwrap();
    let tip = sh(&work, &["rev-parse", "origin/main"]);
    let request = &["--reason", "changed route", "--after", "north"][..];
    let invoke = |args: &[&str]| {
        rig.cmd(&api)
            .current_dir(&work)
            .env("CM_TOKEN_DIR", rig.path("tokens"))
            .env("XDG_CONFIG_HOME", rig.path("config"))
            .args(["study", "again", "speed"])
            .args(args)
            .output()
            .unwrap()
    };
    for args in [request, &["--drop"]] {
        let out = invoke(args);
        let said = text(&out).1;
        assert!(!out.status.success() && said.contains("--lanes"), "{said}");
    }
    assert!(api.requests().is_empty());
    configure_table(&rig, &rig.path(LANES).canonicalize().unwrap());
    for args in [request, &["--drop"]] {
        let out = invoke(args);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(list(&rig, &api).contains("pending"), args == request);
    }
    assert_eq!(sh(&rig.path("origin.git"), &["rev-parse", "main"]), tip);
}

#[test]
fn again_and_drop_refuse_linked_tables_and_never_echo_source_values() {
    use std::os::unix::fs::symlink;
    let rig = planning();
    let api = deferred(&rig);
    let work = rig.path("work").canonicalize().unwrap();
    let marker = "fictional-marker";
    fs::write(rig.path("outside.txt"), marker).unwrap();
    fs::write(work.join("invalid"), marker).unwrap();
    fs::write(work.join("unknown"), format!("lanes = '{marker}'")).unwrap();
    symlink(rig.path("outside.txt"), work.join("link")).unwrap();
    symlink(rig.path("cards/work"), work.join("outside")).unwrap();
    symlink(rig.path(LANES), work.join("redirect")).unwrap();
    for (name, why) in [
        ("link", "symlink"),
        ("redirect", "symlink"),
        ("outside/lanes.toml", "symlink"),
        ("invalid", "invalid lane table"),
        ("unknown", "invalid lane table"),
    ] {
        let table = work.join(name);
        configure_table(&rig, &table);
        for flags in [&[][..], &["--lanes", table.to_str().unwrap()]] {
            for args in [&["--drop"][..], &["--reason", "changed route"]] {
                let out = rig
                    .cmd(&api)
                    .env("XDG_CONFIG_HOME", rig.path("config"))
                    .args(["study", "again", "speed"])
                    .args(flags)
                    .args(args)
                    .output()
                    .unwrap();
                let (stdout, stderr) = text(&out);
                assert!(
                    !out.status.success()
                        && stdout.is_empty()
                        && !stderr.contains(marker)
                        && stderr.contains(why)
                        && stderr.contains("--lanes"),
                    "{name}: {stderr}"
                );
            }
        }
    }
    assert!(api.requests().is_empty());
}

#[test]
fn configured_and_explicit_tables_reject_inline_credentials_before_reading_the_study() {
    let rig = planning();
    let api = deferred(&rig);
    let work = rig.path("cards/work");
    configure_table(&rig, &rig.path(LANES).canonicalize().unwrap());
    let url = "https://demo:fictional@example.invalid/plans";
    sh(
        &work,
        &[
            "config",
            &format!("url.{}.insteadOf", rig.path("cards/origin.git").display()),
            url,
        ],
    );
    sh(&work, &["remote", "set-url", "origin", url]);
    for flags in [&[][..], &["--lanes", "lanes.toml"]] {
        let out = rig
            .cmd(&api)
            .current_dir(&work)
            .env("CM_TOKEN_DIR", rig.path("tokens"))
            .args(["study", "again", "speed", "--reason", "changed route"])
            .env("XDG_CONFIG_HOME", rig.path("config"))
            .args(flags)
            .output()
            .unwrap();
        let said = text(&out).1;
        assert!(
            !out.status.success()
                && said.contains("inline credentials")
                && !said.contains("fictional"),
            "{said}"
        );
    }
    assert!(api.requests().is_empty());
}

#[test]
fn a_lost_wish_reply_recovers_the_same_card_after_the_loop_consumes_it() {
    let rig = planning();
    let api = deferred(&rig);
    let out = rig
        .git_wrapper(
            &api,
            r#"
case " $* " in
  *" push "*) "$CM_TEST_REAL_GIT" "$@" || exit 1
              echo 'reply lost' >&2
              exit 1 ;;
esac
"#,
        )
        .args([
            "study",
            "again",
            "speed",
            "--lanes",
            LANES,
            "--reason",
            "changed route",
            "--after",
            "south",
        ])
        .output()
        .unwrap();
    let said = text(&out).1;
    assert!(
        !out.status.success() && said.contains("reply lost"),
        "{said}"
    );
    fs::remove_file(rig.path("bin/git")).unwrap();
    mark(&rig, "shipped");
    mark(&rig, "enough");
    assert_eq!(pass(&rig, &api), json!([]));
    let before = files(&rig);
    assert_eq!(before.len(), 1);
    mark(&rig, "revised");
    let retry: Value = serde_json::from_str(&again(&rig, &api, "speed", &["south"])).unwrap();
    assert_eq!(
        before[0],
        format!("{CARDS}/{}.md", retry["card"].as_str().unwrap())
    );
    assert!(!list(&rig, &api).contains("pending"));
    assert_eq!(pass(&rig, &api), json!([]));
    assert_eq!(files(&rig), before);
    assert_eq!(requests(&api, "/register").len(), 1);
    assert!(!said.contains("--at") && said.contains("retry"), "{said}");
}

#[test]
fn timestamps_split_costs_at_the_answer_instant_and_expire_within_the_day() {
    let rig = planning();
    let mut line = study("speed", 0.1);
    let today = time::OffsetDateTime::now_utc().date();
    let due = format!("{today}T00:00:00Z");
    line["newest"]["due"] = json!(due);
    line["newest"]["answered"] = json!("2024-01-03T15:00:00+03:00");
    line["newest"]["enough"] = json!({"lane":"blue","runs":2});
    let api = StandIn::start(move |req, _| {
        let body = match req.path.split('?').next().unwrap() {
            "/v1/studies" => json!({"studies":[line]}),
            "/v1/studies/speed" => json!({"line":line,"revisions":[line["newest"]]}),
            "/v1/epochs/demo/runs" => {
                let noon = 1_704_240_000 + 12 * 3600;
                let mut runs = Vec::new();
                for i in 0..8 {
                    runs.push(run(i, "blue", "m", noon - 3600, 1.));
                    runs.push(run(i + 8, "blue", "m", noon + 3600, 2.));
                }
                json!({"runs":runs,"by_stage":{},"by_model":{}})
            }
            p => panic!("{p}"),
        };
        (200, body.to_string())
    });
    for report in [
        list(&rig, &api),
        command(&rig, &api, &["show", "speed", "--lanes", LANES]),
    ] {
        assert!(
            report.contains("$1.0000 to $2.0000") && report.contains(&format!("due {due}")),
            "{report}"
        );
    }
}

#[test]
fn saved_keys_survive_header_edits_and_rule_moves() {
    let rig = planning();
    let work = rig.path("cards/work");
    let table = fs::read_to_string(rig.path(LANES))
        .unwrap()
        .replace("[files]", "[files]\n\"rule/route\" = \"policy/boat.md\"")
        .replace("rules = []", "rules = ['route']");
    let old = commit(
        &work,
        &[("lanes.toml", &table), ("policy/boat.md", "one two")],
        "Original",
    );
    let new = commit(
        &work,
        &[
            ("lanes.toml", &table.replace("boat", "ferry")),
            ("policy/ferry.md", "one three"),
        ],
        "Move",
    );
    fs::write(rig.path(LANES), table.replace("boat", "local")).unwrap();
    let mut line = study("speed", 0.5);
    for (side, effort, commit) in [("kept", "low", &old), ("current", "medium", &new)] {
        line["newest"][side] =
            json!({"steers":{"lane blue: effort":effort},"rests_on":{"rule/route":commit}});
    }
    let api = StandIn::start(move |req, _| {
        let body = match req.path.split('?').next().unwrap() {
            "/v1/studies" => json!({"studies":[line]}),
            "/v1/studies/speed" => json!({"line":line,"revisions":[line["newest"]]}),
            "/v1/epochs/demo/runs" => {
                let mut runs = Vec::new();
                for i in 0..16 {
                    runs.push(run(i, "blue", "m", 1_704_239_999, 1.4));
                    runs.push(run(i + 16, "blue", "m", 1_704_240_001, 1.));
                }
                json!({"runs":runs,"by_stage":{},"by_model":{}})
            }
            p => panic!("{p}"),
        };
        (200, body.to_string())
    });
    let show = command(&rig, &api, &["show", "speed", "--lanes", LANES]);
    for report in [list(&rig, &api), show.clone()] {
        for want in ["low to medium", "1/2 new words", "$1.4000 to $1.0000"] {
            assert!(report.contains(want), "{want} in {report}");
        }
    }
    assert!(
        show.contains(&format!("rule/route kept {old}, current {new}")),
        "{show}"
    );
    assert!(
        show.contains("lane blue: effort kept low, current medium"),
        "{show}"
    );
}

#[test]
fn a_redirected_push_cannot_send_a_wish_to_a_second_repository() {
    let rig = planning();
    let api = deferred(&rig);
    sh(
        &rig.path("cards/work"),
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            rig.path("origin.git").to_str().unwrap(),
        ],
    );
    let out = rig
        .cmd(&api)
        .args([
            "study",
            "again",
            "speed",
            "--lanes",
            LANES,
            "--reason",
            "changed route",
        ])
        .output()
        .unwrap();
    assert!(!out.status.success() && text(&out).1.contains("shared fetch and push URL"));
    assert!(api.requests().is_empty());
}

#[test]
fn malformed_wishes_do_not_hide_other_requests_or_force_unneeded_pages() {
    let rig = planning();
    let api = deferred(&rig);
    commit(
        &rig.path("cards/work"),
        &[("store/factory/study-wishes/demo/wind.json", "{}")],
        "Broken wish",
    );
    again(&rig, &api, "speed", &["north"]);
    mark(&rig, "shipped");
    mark(&rig, "enough");
    let out = rig
        .cmd(&api)
        .args(["study", "list", "--lanes", LANES])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(
        out.status.success() && stdout.contains("ready for the next standing pass"),
        "{stdout} {stderr}"
    );
    assert!(
        stderr.contains("wind.json") && stderr.contains("missing field"),
        "{stderr}"
    );
    assert_eq!(pass(&rig, &api), json!([]));
    assert_eq!(requests(&api, "/register").len(), 1);
    assert_eq!(requests(&api, "/ended").len(), 2);
}
