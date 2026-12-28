//! Requests on a planning origin and registrations on a separate API.
use super::*;

const TEXT: &str = "+++\nid = 'speed'\nasks = 'How fast?'\nsteers = ['lane blue: effort']\nrests_on = []\nanswered = '2024-01-03'\nanswer = 'six seconds'\nchanges = 'Keep if faster, revert if slower'\n+++\nTime the ferry twice.\n";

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
    let api = StandIn::start(move |req, _| {
        let body = match req.path.split('?').next().unwrap() {
            "/v1/studies/speed" if req.method == "PUT" => {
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
                    "lower" => (1.4, 1.),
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
        "$1.0000 to $1.4000",
        "$1.4000 to $1.0000",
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
        "How fast?",
        "six seconds",
        "Time the ferry twice.",
        "Keep if faster, revert if slower",
        "Land the new answer",
        "changed route",
        "first",
        &format!("studies/{id}.md"),
    ] {
        assert!(text.contains(words), "{text}");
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

// Advance the stand-in's evidence without restarting it, keeping registrations
// visible on the next pass. The second shipment is on the archived page.
fn deferred(rig: &Rig) -> StandIn {
    let service = rig.basic(vec![]);
    let home = rig.path("home");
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
                line["newest"]["text"] = json!("Follow the trail");
            }
            line["cards"] = opened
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
            EVENTS => json!({"lineage":"l-1","page":"all","entries":[
                {"seq":1,"at":1,"actor":"t","verb":"create","opened":*opened.borrow()}
            ]}),
            p if p.ends_with("/register") => {
                assert_eq!(req.json(), json!({"lane":"study"}));
                let id = p.split('/').nth(5).unwrap();
                if opened.borrow().iter().any(|name| name == id) {
                    return (409, problem("card_exists", "already filed"));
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
    assert!(!body.contains("Follow the trail"));
    assert!(!list(&rig, &api).contains("pending"));
    assert_eq!(pass(&rig, &api), json!([]));
    let sent = requests(&api, "/register");
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].header("authorization"),
        requests(&api, DEMAND)[0].header("authorization")
    );
    assert!(!rig.path("tokens/demo/plan.jwt").exists());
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
    for id in ["speed", "wind", "distance"] {
        again(&rig, &api, id, &[]);
    }
    assert_eq!(list(&rig, &api).matches("1/2 blue runs").count(), 3);
    assert_eq!(pass(&rig, &api), json!([]));
    assert!(files(&rig).is_empty());
    mark(&rig, "enough");
    for _ in 0..2 {
        assert_eq!(pass(&rig, &api), json!([]));
        assert_eq!(files(&rig).len(), 2);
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
