//! Exercise the standing loop against a planning origin and a separate API.
use super::*;

const CARDS: &str = "store/factory/cards/demo";

fn planning() -> Rig {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("second", "codex-exec", "model-b", "high"),
    ]);
    let lanes = fs::read_to_string(rig.path(LANES))
        .unwrap()
        .replace(
            "name = \"build\"",
            "name = \"build\", repos = ['o/r', 'o/shared']",
        )
        .replace(
            "name = \"second\"",
            "name = \"second\", repos = ['o/shared']",
        );
    fs::write(
        rig.path(LANES),
        lanes
            + r#"
[[lanes]]
worker = "person"
kit = false
lane = { name = "mac", asks = 2, preflight = false, after = [], adopts = false }
"#,
    )
    .unwrap();
    rig
}

pub(super) fn card(id: &str, repo: &str, extra: &str) -> String {
    format!(
        "+++\nname = 'cmrn:demo:card/{id}'\ntitle = 'Work'\nclasses = ['change']\nrepo = '{repo}'\nrelies_on = []\n{extra}\n+++\n\nWork.\n"
    )
}

pub(super) fn push(rig: &Rig, files: &[(&str, &str)]) {
    let files: Vec<_> = files
        .iter()
        .map(|(name, text)| (format!("{CARDS}/{name}.md"), *text))
        .collect();
    let files: Vec<_> = files
        .iter()
        .map(|(path, text)| (path.as_str(), *text))
        .collect();
    commit(&rig.path("cards/work"), &files, "Plan work");
}

pub(super) fn created(id: &str) -> (u16, String) {
    (
        200,
        json!({"repeated":false, "receipt":{"kind":"created","card":id}, "opened":[id]})
            .to_string(),
    )
}

fn recording(service: Api) -> StandIn {
    let opened = RefCell::new(Vec::new());
    StandIn::start(move |req, _| {
        if events_read(req) {
            return (
                200,
                json!({"lineage":"l-1","page":"all","entries":[
                    {"seq":1,"at":1,"actor":"t","verb":"create","opened":*opened.borrow()}
                ]})
                .to_string(),
            );
        }
        if req.path.ends_with("/register") {
            let id = req.path.split('/').nth(5).unwrap();
            opened.borrow_mut().push(id.to_owned());
            return created(id);
        }
        service.answer(req)
    })
}

fn pass(rig: &Rig, api: &StandIn) -> Value {
    let next = requests(api, UNREGISTERED).len() + 1;
    let runner = rig.run(api, "60");
    let report = calls(api, UNREGISTERED, next);
    runner.stop();
    report[next - 1].json()["files"].clone()
}

fn shared_repo() -> Rig {
    let rig = Rig::new();
    rig.configure(
        &["build", "study", "rules", "second"].map(|lane| (lane, "codex-exec", "model-a", "high")),
    );
    let mut table = fs::read_to_string(rig.path(LANES)).unwrap();
    for (name, repos) in [
        ("build", "'o/r', 'o/shared'"),
        ("study", "'o/r', 'o/only'"),
        ("rules", "'o/r', 'o/shared'"),
        ("second", "'o/shared'"),
    ] {
        let key = format!("name = \"{name}\"");
        table = table.replace(&key, &format!("{key}, repos = [{repos}]"));
    }
    fs::write(rig.path(LANES), table).unwrap();
    rig
}

#[test]
fn kind_routes_shared_repositories_and_leaves_untyped_cards_ambiguous() {
    let rig = shared_repo();
    push(
        &rig,
        &[
            ("code", &card("code", "O/R", "kind = 'build'")),
            ("read", &card("read", "o/r", "kind = 'study'")),
            ("measure", &card("measure", "o/r", "kind = 'eval'")),
            ("plan", &card("plan", "o/r", "kind = 'design'")),
            (
                "named",
                &card("named", "o/r", "kind = 'build'\nlane = 'rules'"),
            ),
            ("bare", &card("bare", "o/r", "")),
            ("several", &card("several", "o/shared", "kind = 'build'")),
            ("none", &card("none", "o/only", "kind = 'build'")),
            ("outside", &card("outside", "o/other", "kind = 'study'")),
        ],
    );
    let api = recording(rig.basic(vec![]));
    let failed = pass(&rig, &api);
    for (name, lane) in [
        ("code", "build"),
        ("read", "study"),
        ("measure", "study"),
        ("plan", "study"),
        ("named", "rules"),
    ] {
        assert_eq!(
            requests(&api, &format!("/{name}/register"))[0].json(),
            json!({"lane":lane}),
            "{failed}"
        );
    }
    assert_eq!(requests(&api, "/register").len(), 5);
    assert_eq!(
        failed,
        json!([
            {"file":"bare.md","reason":"build, study, rules list o/r. Set lane in the header"},
            {"file":"none.md","reason":"no lane besides study and rules lists o/only. Set lane in the header"},
            {"file":"outside.md","reason":"study does not list o/other. Set lane in the header"},
            {"file":"several.md","reason":"build, second list o/shared. Set lane in the header"},
        ])
    );
}

#[test]
fn create_prints_its_choice_and_respects_explicit_lanes_before_pushing() {
    let rig = shared_repo();
    token(&rig.path("tokens"), "demo", "plan", None);
    let api = StandIn::start(|req, _| created(req.path.rsplit('/').next().unwrap()));
    fs::create_dir_all(rig.path("config/cm")).unwrap();
    let table = rig.path("config/cm/lanes.toml");
    fs::copy(rig.path(LANES), &table).unwrap();
    let create = |id: &str, header: &str, args: &[&str]| {
        let path = rig.path(&format!("cards/work/{id}.md"));
        fs::write(&path, card(id, "o/r", header)).unwrap();
        rig.cmd(&api)
            .env("XDG_CONFIG_HOME", rig.path("config"))
            .args(["card", "create", "--file"])
            .arg(path)
            .args(args)
            .output()
            .unwrap()
    };
    let out = create("x", "kind = 'eval'", &[]);
    assert!(
        out.status.success() && text(&out).0.contains("lane=study"),
        "{:?}",
        text(&out)
    );
    assert_eq!(requests(&api, "/cards/x")[0].json()["lane"], "study");

    rig.lane_table(&[("build", "codex-exec", "model-a", "high")], &[]);
    fs::copy(rig.path(LANES), &table).unwrap();
    let main = || sh(&rig.path("cards/origin.git"), &["rev-parse", "main"]);
    let before = main();
    let named = "kind = 'design'\nlane = 'rules'";
    for (header, args, why) in [
        (
            "kind = 'study'",
            &[][..],
            "no study lane in the table. Set lane in the header",
        ),
        (
            named,
            &["--lane", "build"],
            "lane build differs from header lane rules",
        ),
        ("kind = 'typo'", &[], "unknown variant"),
    ] {
        let out = create("bad", header, args);
        assert!(
            !out.status.success() && text(&out).1.contains(why),
            "{:?}",
            text(&out)
        );
    }
    assert_eq!(main(), before);
    assert!(requests(&api, "/cards/bad").is_empty());

    fs::remove_file(table).unwrap();
    let out = create("flag", "kind = 'study'", &["--lane", "build"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(requests(&api, "/cards/flag")[0].json()["lane"], "build");
    let out = create("named", named, &["--json"]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["lane"],
        "rules"
    );
    assert_eq!(requests(&api, "/cards/named")[0].json()["lane"], "rules");
}

#[test]
fn a_push_without_a_plan_token_reaches_the_sole_builder_or_the_named_person() {
    let rig = planning();
    let service = rig.basic(vec![lane("mac", &["manual"], 1, 0)]);
    let api = recording(service);
    let work = rig.path("cards/work");
    let other = rig.path("writer");
    sh(
        rig.dir.path(),
        &["clone", "-q", "-b", "main", "cards/origin.git", "writer"],
    );
    sh(&other, &["config", "user.name", "t"]);
    sh(&other, &["config", "user.email", "t@example.invalid"]);
    fs::write(work.join(".git/FETCH_HEAD"), "another fetch\n").unwrap();
    let checkout = || {
        (
            sh(&work, &["for-each-ref"]),
            fs::read(work.join(".git/FETCH_HEAD")).unwrap(),
        )
    };
    let before_push = checkout();
    let runner = rig.run(&api, "1");
    calls(&api, UNREGISTERED, 1);
    commit(
        &other,
        &[
            (&format!("{CARDS}/task.md"), &card("task", "O/R", "")),
            (
                &format!("{CARDS}/manual.md"),
                &card("manual", "o/shared", "lane = 'mac'"),
            ),
            (&format!("{CARDS}/nested/ignore.md"), "broken"),
            ("designs/ignore.md", "broken"),
            ("store/factory/cards/other/ignore.md", "broken"),
        ],
        "Add cards",
    );
    let before = requests(&api, UNREGISTERED).len();
    calls(&api, UNREGISTERED, before + 2);
    assert_eq!(requests(&api, "/register").len(), 2);
    calls(&api, UNREGISTERED, before + 3);
    runner.stop();
    let sent = requests(&api, "/register");
    assert_eq!(sent.len(), 2);
    assert!(sent[0].path.ends_with("/manual/register"));
    assert_eq!(sent[0].json(), json!({"lane":"mac"}));
    assert!(sent[1].path.ends_with("/task/register"));
    assert_eq!(sent[1].json(), json!({"lane":"build"}));
    let demand = requests(&api, DEMAND);
    let run = demand[0].header("authorization").unwrap();
    for req in sent.iter().chain(&requests(&api, UNREGISTERED)) {
        assert!(req.header("authorization") == Some(run));
        assert_eq!(
            req.method,
            if req.path == UNREGISTERED {
                "PUT"
            } else {
                "POST"
            }
        );
    }
    assert!(requests(&api, "/starts").is_empty());
    assert!(requests(&api, "/claims").is_empty());
    assert_eq!(checkout(), before_push);
    assert!(!rig.path("tokens/demo/@plan.jwt").exists());
    assert!(
        requests(&api, UNREGISTERED)
            .iter()
            .all(|r| r.json() == json!({"files":[]}))
    );
}

#[test]
fn cancelled_and_changed_cards_are_left_alone_after_restart() {
    let rig = planning();
    push(
        &rig,
        &[
            ("ended", &card("ended", "o/r", "")),
            (
                "other",
                "broken after registration, mentions owner-question",
            ),
            (
                "live",
                &card("live", "o/shared", "").replace("Work.", "An owner-question example."),
            ),
            (
                "replacement",
                &card("replacement", "o/r", "replaces = ['live']"),
            ),
        ],
    );
    let mut service = rig.basic(vec![]);
    service.events = vec![
        json!({"seq":1,"at":1,"actor":"t","verb":"create","opened":["OTHER"]}),
        json!({"seq":2,"at":2,"actor":"t","verb":"create","receipt":{"kind":"created","card":"live"}}),
        json!({"seq":3,"at":3,"actor":"t","verb":"cancel","receipt":{"kind":"cancelled","cards":["Ended"]}}),
    ];
    let api = service.serve();
    for _ in 0..2 {
        assert_eq!(pass(&rig, &api), json!([]));
    }
    assert!(api.requests().iter().all(|r| !r.path.contains("/cards/")));
}

#[test]
fn board_replaces_failures_and_the_loop_respects_a_stopped_line() {
    let rig = planning();
    push(
        &rig,
        &[
            ("ambiguous", &card("ambiguous", "o/shared", "")),
            ("broken", "+++\nrepo =\n+++\n"),
            ("missing", &card("missing", "o/other", "")),
            ("retry", &card("retry", "o/r", "follows = 'previous'")),
            ("timeout", &card("timeout", "o/r", "")),
            ("valid", &card("valid", "o/r", "follows = 'first'")),
        ],
    );
    let service = rig.basic(vec![]);
    let latest = RefCell::new(json!([]));
    let registered = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        if path == BOARD {
            let mut board = board(json!([]));
            board["unregistered"] = latest.borrow().clone();
            return (200, board.to_string());
        }
        if path == UNREGISTERED {
            *latest.borrow_mut() = req.json()["files"].clone();
        }
        if path.ends_with("/line") {
            let id = path.split('/').nth(5).unwrap();
            let count = if id == "previous" { 2 } else { 1 };
            let caps: Vec<_> = (1..=count)
                .map(|seq| json!({"seq":seq,"at":seq,"why":"cap_rounds","card":id,"bug":"bug"}))
                .collect();
            return (
                200,
                json!({"line":id, "cards":[], "answers":[], "refusals_since":caps}).to_string(),
            );
        }
        if path.ends_with("/timeout/register") {
            return (503, problem("github_timeout", "read timed out"));
        }
        if path == EVENTS && registered.get() {
            return (
                200,
                json!({"lineage":"l-1","page":"all","entries":[
                    {"seq":1,"at":1,"actor":"t","verb":"create","opened":["valid"]}
                ]})
                .to_string(),
            );
        }
        if path.ends_with("/valid/register") {
            registered.set(true);
            return created("valid");
        }
        service.answer(req)
    });
    let failed = pass(&rig, &api);
    assert_eq!(pass(&rig, &api), failed);
    assert_eq!(failed.as_array().unwrap().len(), 5, "{failed}");
    assert!(requests(&api, "/retry/register").is_empty());
    assert_eq!(requests(&api, "/valid/register").len(), 1);
    assert_eq!(requests(&api, "/timeout/register").len(), 2);
    assert_eq!(requests(&api, "/first/line").len(), 1);
    let out = rig.cmd(&api).arg("board").output().unwrap();
    let (plain, err) = text(&out);
    assert!(out.status.success(), "{err}");
    for (name, reason) in [
        ("ambiguous", "build, second list o/shared. Set lane"),
        ("broken", "its header"),
        ("missing", "no lane lists o/other. Set lane"),
        (
            "retry",
            "line of previous stops at 2 failed builds (could not file previous-stopped",
        ),
        ("timeout", "github_timeout: read timed out"),
    ] {
        let lines: Vec<_> = plain
            .lines()
            .filter(|l| l.contains(&format!("{name}.md")))
            .collect();
        assert_eq!(lines.len(), 1, "{plain}");
        assert!(lines[0].contains(reason), "{plain}");
    }
    let out = rig.cmd(&api).args(["board", "--json"]).output().unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["unregistered"],
        failed
    );
    sh(&rig.path("cards/work"), &["rm", "-qr", CARDS]);
    commit(&rig.path("cards/work"), &[], "Remove drafts");
    assert_eq!(pass(&rig, &api), json!([]));
}

#[test]
fn concurrent_loops_and_a_lost_reply_settle_on_the_taken_name() {
    let first = planning();
    let second = planning();
    for rig in [&first, &second] {
        push(rig, &[("once", &card("once", "o/r", ""))]);
    }
    let service = first.basic(vec![]);
    let taken = Cell::new(false);
    let api = StandIn::start_with(move |req, _| {
        if req.path.ends_with("/once/register") {
            if !taken.replace(true) {
                return Reply::Disconnect;
            }
            return (409, problem("card_exists", "already filed")).into();
        }
        service.answer(req).into()
    });
    let held = api.hold(1, |r| r.path == EVENTS);
    let runner = first.run(&api, "60");
    calls(&api, EVENTS, 1);
    let lost = pass(&second, &api);
    assert_eq!(lost[0]["file"], "once.md");
    held.send(()).unwrap();
    let reports = calls(&api, UNREGISTERED, 2);
    runner.stop();
    assert_eq!(reports[1].json(), json!({"files":[]}));
    assert_eq!(requests(&api, "/register").len(), 2);
}

#[test]
fn an_interrupted_pass_resumes_with_the_next_file_without_clearing_the_board() {
    let rig = planning();
    push(
        &rig,
        &[("a", &card("a", "o/r", "")), ("b", &card("b", "o/r", ""))],
    );
    let api = recording(rig.basic(vec![]));
    let held = api.hold(1, |r| r.path.ends_with("/a/register"));
    let runner = rig.run(&api, "60");
    calls(&api, "/a/register", 1);
    runner.interrupt();
    held.send(()).unwrap();
    runner.finish();
    assert!(requests(&api, UNREGISTERED).is_empty());
    assert!(requests(&api, "/b/register").is_empty());
    assert_eq!(pass(&rig, &api), json!([]));
    assert_eq!(requests(&api, "/a/register").len(), 1);
    assert_eq!(requests(&api, "/b/register").len(), 1);
}

#[test]
fn a_pushed_child_and_explicit_create_are_never_taken_as_roots() {
    let rig = planning();
    push(&rig, &[("other", &card("other", "o/r", ""))]);
    token(&rig.path("tokens"), "demo", "plan", None);
    let service = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/other/register") {
            return created("other");
        }
        if req.path.ends_with("/line") {
            return (
                200,
                json!({"line":"old","cards":[],"answers":[],"refusals_since":[]}).to_string(),
            );
        }
        if req.path.ends_with("/children/child") || req.path.ends_with("/cards/explicit") {
            return (409, problem("not_ready", "interrupted filing"));
        }
        service.answer(req)
    });
    // Both commands publish, then the write is refused. No event can hide those names.
    for (name, args) in [
        (
            "explicit",
            &["card", "create", "--lane", "second", "--follows", "old"][..],
        ),
        (
            "child",
            &[
                "child",
                "--lane",
                "build",
                "--claim",
                "claim-1",
                "--on",
                "second",
                "--front",
                "--new-line",
            ],
        ),
    ] {
        let path = rig.path(&format!("cards/work/{CARDS}/{name}.md"));
        fs::write(&path, card(name, "o/shared", "")).unwrap();
        let out = rig
            .cmd(&api)
            .args(args)
            .arg("--file")
            .arg(path)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            text(&out).1.contains("interrupted filing"),
            "{:?}",
            text(&out)
        );
    }
    let child = requests(&api, "/children/child")[0].json();
    assert_eq!(child["front"], true);
    assert_eq!(child["lane"], "second");
    let explicit = requests(&api, "/cards/explicit")[0].json();
    assert_eq!(explicit["follows"], "old");
    assert_eq!(explicit["lane"], "second");
    assert_eq!(pass(&rig, &api), json!([]));
    let sent = requests(&api, "/register");
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/other/register"));
}

#[test]
fn a_separate_push_for_at_stays_reserved_through_corrections() {
    let rig = planning();
    let work = rig.path("cards/work");
    let api = recording(rig.basic(vec![]));
    for subject in ["Add replacement", "Correct replacement"] {
        let path = format!("{CARDS}/next.md");
        fs::create_dir_all(work.join(CARDS)).unwrap();
        fs::write(work.join(&path), card("next", "o/r", "") + subject).unwrap();
        sh(&work, &["add", &path]);
        sh(
            &work,
            &[
                "commit",
                "-m",
                subject,
                "--trailer",
                "Cm-Registration: explicit",
                "--trailer",
                "Reviewed-by: test",
            ],
        );
        sh(&work, &["push", "origin", "HEAD:main"]);
        // A later unrelated push must not change who owns this file.
        push(
            &rig,
            &[(
                "ordinary",
                &card("ordinary", "o/r", "").replace("Work.", subject),
            )],
        );
        assert_eq!(pass(&rig, &api), json!([]));
        assert!(requests(&api, "/next/register").is_empty());
    }
    assert_eq!(requests(&api, "/ordinary/register").len(), 1);
}

fn after(id: &str, prior: &str) -> String {
    card(id, "o/r", "").replace(
        "relies_on = []",
        &format!("relies_on = ['cmrn:demo:card/{prior}']"),
    )
}

#[test]
fn a_refused_registration_lists_the_file_and_missing_dependency() {
    let rig = planning();
    push(&rig, &[("later", &after("later", "first"))]);
    let service = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/later/register") {
            return (409, problem("rely_on_missing", "first is missing"));
        }
        service.answer(req)
    });
    let files = pass(&rig, &api);
    assert_eq!(files[0]["file"], "later.md", "{files}");
    let reason = files[0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("rely_on_missing: first is missing"),
        "{reason}"
    );
}

#[test]
fn a_batch_registers_dependencies_and_predecessors_before_their_users() {
    let rig = planning();
    push(
        &rig,
        &[
            ("a", &after("a", "b")),
            ("b", &card("b", "o/r", "follows = 'c'")),
            ("c", &after("c", "D")),
            ("d", &card("d", "o/r", "")),
        ],
    );
    let service = rig.basic(vec![]);
    let opened = RefCell::new(Vec::new());
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/c/line") {
            if !opened.borrow().contains(&"c".to_owned()) {
                return (404, problem("no_such_card", "no predecessor yet"));
            }
            return (
                200,
                json!({"line":"c","cards":[],"answers":[],"refusals_since":[]}).to_string(),
            );
        }
        if req.path.ends_with("/register") {
            let id = req.path.split('/').nth(5).unwrap();
            let needs = match id {
                "a" => Some("b"),
                "c" => Some("d"),
                _ => None,
            };
            if needs.is_some_and(|prior| !opened.borrow().contains(&prior.to_owned())) {
                return (409, problem("rely_on_missing", "no dependency yet"));
            }
            opened.borrow_mut().push(id.to_owned());
            return created(id);
        }
        service.answer(req)
    });
    assert_eq!(pass(&rig, &api), json!([]));
    assert_eq!(requests(&api, "/register").len(), 4);
}

mod studies;

fn queued_question() -> (Rig, String, String) {
    let rig = planning();
    let text = card("question", "o/r", "lane = 'disputes'").replace("'change'", "'owner-question'");
    push(&rig, &[("question", &text)]);
    let commit = sh(&rig.path("cards/work"), &["rev-parse", "HEAD"]);
    (rig, text, commit)
}

#[test]
fn confirmation_reads_one_card_as_unrelated_events_double() {
    let (rig, text, commit) = queued_question();
    let view = question_view(&question_created(129, "question", &commit, &text));
    for taken in [false, true] {
        let bytes = [64, 128].map(|count| {
            let mut service = rig.basic(vec![]);
            service.events = (1..=count)
                .map(|seq| {
                    json!({"seq":seq,"at":rig.now,"actor":"t","verb":"create",
                        "opened":[format!("other-{seq}")]})
                })
                .collect();
            let body = view.to_string();
            let (sent, received) = mpsc::channel();
            let confirming = Cell::new(false);
            let api = StandIn::start(move |req, _| {
                if req.path.ends_with("/question/register") {
                    confirming.set(true);
                    return if taken {
                        (409, problem("card_exists", "already filed"))
                    } else {
                        created("question")
                    };
                }
                if req.path == UNREGISTERED {
                    confirming.set(false);
                }
                let question = req.path.ends_with("/cards/question");
                let reply = if question {
                    assert!(confirming.get());
                    assert_eq!(req.method, "GET");
                    quota::assert_scope(req, "read");
                    (200, body.clone())
                } else {
                    service.answer(req)
                };
                if confirming.get() && (question || events_read(req)) {
                    sent.send((req.path.clone(), reply.1.len())).unwrap();
                }
                reply
            });
            assert_eq!(pass(&rig, &api), json!([]));
            assert_eq!(requests(&api, "/register").len(), 1);
            assert_eq!(requests(&api, "/cards/question").len(), 1);
            let reads: Vec<_> = received.try_iter().collect();
            assert_eq!(reads.len(), 1, "{reads:?}");
            assert_eq!(reads[0].0, "/v1/epochs/demo/cards/question");
            reads[0].1
        });
        assert!(bytes[0] > 0);
        assert_eq!(bytes[0], bytes[1]);
    }
}

#[test]
fn racing_and_already_taken_questions_require_the_same_file_and_destination() {
    for (destination, other) in [("disputes", false), ("disputes", true), ("build", false)] {
        let (rig, text, commit) = queued_question();
        let mismatch = other || destination != "disputes";
        let mut creation = question_created(
            2,
            "question",
            &commit,
            if other { "a different question" } else { &text },
        );
        creation["event"]["lane"] = json!(destination);
        let mut view = question_view(&creation);
        // A later edit can hide a mismatch, or change a file that did match.
        let current = if mismatch { &text } else { "edited question" };
        let pin = "b".repeat(40);
        let file =
            json!({"reference":format!("cmrn:demo:card/question@{pin}"), "hash":sha256(current)});
        view["detail"]["role"]["file"] = file.clone();
        view["history"].as_array_mut().unwrap().push(
            json!({"seq":3,"at":3,"actor":"planner","verb":"repin",
            "event":{"verb":"repin","file":file,"from":commit},
            "receipt":{"kind":"repinned","card":"question","pin":pin}}),
        );
        let service = rig.basic(vec![]);
        let taken = Cell::new(false);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/question/register") {
                assert!(!taken.replace(true));
                assert_eq!(req.json(), json!({"lane":"disputes"}));
                quota::assert_scope(req, "run");
                return (409, problem("card_exists", "already filed"));
            }
            if req.path.ends_with("/cards/question") {
                assert!(taken.get());
                return (200, view.to_string());
            }
            if events_read(req) && taken.get() {
                return (
                    200,
                    json!({"lineage":"l-1","page":"all","entries":view["history"]}).to_string(),
                );
            }
            service.answer(req)
        });
        for pass_number in 1..=2 {
            let files = pass(&rig, &api);
            if mismatch {
                assert_eq!(files[0]["file"], "question.md", "{files}");
                let reason = files[0]["reason"].as_str().unwrap();
                if pass_number == 1 {
                    assert!(reason.contains("registration unconfirmed"), "{files}");
                }
                assert!(reason.contains("different file or destination"), "{files}");
            } else {
                assert_eq!(files, json!([]));
            }
        }
        if !mismatch {
            push(
                &rig,
                &[(
                    "question",
                    &text.replace("Work.", "Edited after registration."),
                )],
            );
            assert_eq!(pass(&rig, &api), json!([]));
        }
        assert_eq!(requests(&api, "/question/register").len(), 1);
        assert_eq!(requests(&api, "/cards/question").len(), 1);
    }
}

fn stopped_line(rig: &Rig, older: &str, fail_once: bool) -> StandIn {
    let repo = rig.path("cards/origin.git");
    let tip = sh(&repo, &["rev-parse", "main"]);
    let mut view = expired_view(&json!("first"), 10);
    view["detail"]["role"]["file"] =
        json!({"reference":format!("cmrn:demo:card/older@{tip}"), "hash":sha256(older)});
    let mut service = rig.basic(vec![]);
    service.events = vec![json!({"seq":1,"at":1,"actor":"t","verb":"create","opened":["older"]})];
    let closed = rig.path("bug-closed");
    let cancelled = rig.path("version-cancelled");
    let origin = repo;
    let events = RefCell::new(service.events.clone());
    StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        if path == BOARD && !closed.exists() {
            return named::live(json!([named::card("bug-3", "triage")]));
        }
        if events_read(req) {
            return (
                200,
                json!({"lineage":"l-1","page":"all","entries":*events.borrow()}).to_string(),
            );
        }
        if path.ends_with("/older/line") {
            let (lane, state) = if cancelled.exists() {
                ("second", "cancelled")
            } else {
                ("build", "planned")
            };
            let mut seqs = vec![3, 4];
            if events.borrow().len() > 1 {
                // The owner answered the question filed at 5, then two more builds failed.
                seqs.extend([6, 7]);
            }
            let caps: Vec<_> = seqs.into_iter()
                .map(|seq| json!({"seq":seq,"at":seq,"why":"cap_rounds","card":"older","bug":format!("bug-{seq}")}))
                .collect();
            let mut refused = vec![json!({"seq":2,"at":2,"why":"refusal","card":"older",
                "bug":"bug-2","reason":"missing example"})];
            refused.extend_from_slice(&caps);
            return (200,json!({"line":"older","answers":[], "refusals_since":caps,
                "cards":[{"card":"older","seq":1,"version":1,"lane":lane,"state":state,"refusals":refused}]}).to_string());
        }
        if path.ends_with("/cards/older") {
            return (200, view.to_string());
        }
        if path.ends_with("/cards/older-stopped") {
            let mut answered = question_view(&events.borrow()[1]);
            answered["line"]["state"] = json!("shipped");
            answered["detail"]["standing"] = json!({"kind":"done","submission":{"adopts":[]}});
            return (200, answered.to_string());
        }
        if path.ends_with("/older-stopped/register") {
            quota::assert_scope(req, "run");
            assert_eq!(req.json(), json!({"lane":"disputes"}));
            if fail_once && !closed.exists() {
                fs::write(&closed, "").unwrap();
                return (503, problem("github_timeout", "read timed out"));
            }
            let commit = sh(&origin, &["rev-parse", "main"]);
            let text = sh(
                &origin,
                &["show", &format!("main:{CARDS}/older-stopped.md")],
            ) + "\n";
            events
                .borrow_mut()
                .push(question_created(5, "older-stopped", &commit, &text));
            return created("older-stopped");
        }
        service.answer(req)
    })
}

#[test]
fn the_loop_keeps_the_line_refusal_when_registering_its_question_fails() {
    let rig = planning();
    let older = card("older", "o/r", "");
    push(
        &rig,
        &[
            ("older", &older),
            ("retry", &card("retry", "o/r", "follows = 'older'")),
        ],
    );
    let repo = rig.path("cards/origin.git");
    let api = stopped_line(&rig, &older, true);
    let failed = pass(&rig, &api);
    let reason = failed[0]["reason"].as_str().unwrap();
    for phrase in [
        "line of older stops at 2 failed builds",
        "A build counts when it runs out of review rounds. Preflight returns do not count.",
        "queued older-stopped on main",
        "read timed out",
    ] {
        assert!(reason.contains(phrase), "{failed}");
    }
    assert!(requests(&api, "/retry/register").is_empty());
    assert!(!rig.path("tokens/demo/@plan.jwt").exists());
    let file = sh(&repo, &["show", &format!("main:{CARDS}/older-stopped.md")]);
    assert!(file.contains("lane = \"disputes\""));
    assert!(
        !sh(&repo, &["log", "-1", "--format=%B", "main"]).contains("Cm-Registration: explicit")
    );
    assert!(file.contains(
        "v1 older; preflight, bug-2: missing example; round cap, bug-3; round cap, bug-4"
    ));
    let next = pass(&rig, &api);
    assert_eq!(next.as_array().unwrap().len(), 1, "{next}");
    assert_eq!(next[0]["file"], "retry.md");
    assert!(
        next[0]["reason"]
            .as_str()
            .unwrap()
            .contains("stops at 2 failed builds"),
        "{next}"
    );
    assert_eq!(requests(&api, "/older-stopped/register").len(), 2);
    assert_eq!(requests(&api, "/register").len(), 2);
    assert!(!sh(&repo, &["ls-tree", "-r", "--name-only", "main"]).contains("stopped-2"));
}

const STOP: &[&str] = &["card", "stop", "--card", "older"];
const CREATE: &[&str] = &["card", "create", "--lane", "second"];
const CHILD: &[&str] = &[
    "child", "--lane", "build", "--claim", "claim-1", "--on", "second",
];

#[test]
fn a_child_reuses_the_queued_question_until_the_next_pass() {
    retry_question(CHILD);
}

#[test]
fn card_create_reuses_the_queued_question_until_the_next_pass() {
    retry_question(CREATE);
}

fn versions(rig: &Rig, older: &str) -> String {
    commit(
        &rig.path("cards/work"),
        &[
            ("cards/demo/older.md", older),
            ("cards/demo/next.md", &card("next", "o/r", "")),
        ],
        "First version",
    )
}

fn retry_question(args: &[&str]) {
    for named in [false, true] {
        let rig = planning();
        let work = rig.path("cards/work");
        let repo = rig.path("cards/origin.git");
        let older = card("older", "o/r", "");
        let before = versions(&rig, &older);
        let api = stopped_line(&rig, &older, false);
        token(&rig.path("planner"), "demo", "read", None);
        token(&rig.path("planner"), "demo", "plan", None);
        let mut command = rig.cmd(&api);
        command.env("CM_TOKEN_DIR", "planner").args(args).args([
            "--follows",
            "older",
            "--file",
            "cards/work/cards/demo/next.md",
        ]);

        let active = named.then(|| drain::motorcade(&rig));
        let mut attempt = |id: &str| {
            let out = command.output().unwrap();
            let err = text(&out).1;
            assert!(
                !out.status.success() && err.contains("2 failed builds"),
                "{err}"
            );
            assert!(err.contains(&format!("queued {id} on main")), "{err}");
            assert!(err.contains(&format!("owner answers {id}.")), "{err}");
            err
        };
        assert!(attempt("older-stopped").contains("v1 older build planned"));
        let tip = sh(&repo, &["rev-parse", "main"]);
        assert_eq!(
            sh(&repo, &["diff", "--name-only", &before, "main"]),
            format!("{CARDS}/older-stopped.md")
        );
        fs::write(rig.path("bug-closed"), "").unwrap();
        assert!(attempt("older-stopped").contains("v1 older build planned"));
        fs::write(rig.path("version-cancelled"), "").unwrap();
        assert!(attempt("older-stopped").contains("v1 older second cancelled"));
        assert_eq!(sh(&repo, &["rev-parse", "main"]), tip);
        if let Some((motorcade, runner)) = active {
            drain::more_passes(&motorcade, 1);
            runner.stop();
            assert!(requests(&motorcade, UNREGISTERED).is_empty());
            assert!(requests(&motorcade, "/register").is_empty());
        }
        assert!(requests(&api, "/register").is_empty());
        assert_eq!(pass(&rig, &api), json!([]));
        assert_eq!(requests(&api, "/register").len(), 1);
        assert_eq!(requests(&api, "/older-stopped/register").len(), 1);
        assert_eq!(requests(&api, "/cards/older-stopped").len(), 1);

        attempt("older-stopped-2");
        let second = format!("{CARDS}/older-stopped-2.md");
        let question = sh(&repo, &["show", &format!("main:{second}")]) + "\n";
        assert!(question.contains("bug-7"), "{question}");
        assert!(
            question.contains("failed builds since older-stopped was filed: 2"),
            "{question}"
        );

        // Occupy both paths with near matches, even down to the name.
        sh(&work, &["pull", "-q", "--ff-only", "origin", "main"]);
        let edited = question.replace("An answer from the owner.", "Something else.");
        let other = question
            .replace("older-stopped-2", "older-stopped-3")
            .replace("lane = \"disputes\"", "lane = \"build\"");
        commit(
            &work,
            &[
                (&second, &edited),
                (&format!("{CARDS}/older-stopped-3.md"), &other),
            ],
            "Other files",
        );
        attempt("older-stopped-4");
    }
}

// The question cm queued before the wording changed, including the final newline.
const PREVIOUS: &str = r#"+++
name = "cmrn:demo:card/older-stopped"
title = "The card line older stopped after 2 refusals: what next?"
classes = ["owner-question"]
lane = "disputes"
repo = "o/r"
relies_on = []
+++

The card line older was refused 2 times and stops until the owner answers this card.

```text
v1 older; preflight, bug-2: missing example; round cap, bug-3; round cap, bug-4
refusals since the line began: 2
```

## Outcome

The owner says what happens to the line: drop it, or what the next version must change.

## Acceptance

An answer from the owner.
"#;

#[test]
fn retry_before_the_next_scan_reuses_the_previous_question() {
    for args in [STOP, CREATE, CHILD] {
        let rig = planning();
        let work = rig.path("cards/work");
        let repo = rig.path("cards/origin.git");
        let older = card("older", "o/r", "");
        versions(&rig, &older);
        push(&rig, &[("older-stopped", PREVIOUS)]);
        let tip = sh(&repo, &["rev-parse", "main"]);
        let api = stopped_line(&rig, &older, true);
        let failed = pass(&rig, &api);
        assert_eq!(failed[0]["file"], "older-stopped.md", "{failed}");
        assert!(
            failed[0]["reason"]
                .as_str()
                .unwrap()
                .contains("read timed out"),
            "{failed}"
        );
        assert_eq!(requests(&api, "/older-stopped/register").len(), 1);

        let mut retry = rig.cmd(&api);
        retry
            .current_dir(&work)
            .env("CM_TOKEN_DIR", rig.path("tokens"))
            .args(args);
        if args != STOP {
            retry.args(["--follows", "older", "--file", "cards/demo/next.md"]);
        }
        let out = retry.output().unwrap();
        let (stdout, stderr) = text(&out);
        assert_eq!(out.status.success(), args == STOP, "{stdout}{stderr}");
        let status = if args == CHILD {
            "queued older-stopped on main"
        } else {
            "filed older-stopped on disputes"
        };
        assert!(
            format!("{stdout}{stderr}").contains(status),
            "{stdout}{stderr}"
        );
        assert_eq!(
            requests(&api, "/register").len(),
            if args == CHILD { 1 } else { 2 }
        );
        assert_eq!(sh(&repo, &["rev-parse", "main"]), tip);

        assert_eq!(pass(&rig, &api), json!([]));
        assert_eq!(requests(&api, "/register").len(), 2);
        assert_eq!(requests(&api, "/older-stopped/register").len(), 2);
        assert_eq!(requests(&api, "/cards/older-stopped").len(), 1);
        assert_eq!(sh(&repo, &["rev-parse", "main"]), tip);
        assert_eq!(
            sh(&repo, &["ls-tree", "-r", "--name-only", "main", CARDS]),
            format!("{CARDS}/older-stopped.md")
        );
        assert_eq!(
            sh(&repo, &["show", &format!("main:{CARDS}/older-stopped.md")]) + "\n",
            PREVIOUS
        );
    }
}

#[test]
fn a_retry_skips_near_matches_to_the_previous_question() {
    let rig = planning();
    let older = card("older", "o/r", "");
    versions(&rig, &older);
    let previous = |n| PREVIOUS.replace("older-stopped", &format!("older-stopped-{n}"));
    push(
        &rig,
        &[
            (
                "older-stopped",
                &PREVIOUS.replace("missing example", "missing test"),
            ),
            (
                "older-stopped-2",
                &previous(2).replace("the line began", "older shipped"),
            ),
            (
                "older-stopped-3",
                &previous(3).replace("began: 2", "began: 3"),
            ),
            ("older-stopped-4", &previous(4).replace("o/r", "o/other")),
            ("older-stopped-5", PREVIOUS),
            ("older-stopped-6", previous(6).trim_end()),
            ("older-stopped-7", &previous(7)),
        ],
    );
    let repo = rig.path("cards/origin.git");
    let tip = sh(&repo, &["rev-parse", "main"]);
    let api = stopped_line(&rig, &older, false);
    let out = rig
        .cmd(&api)
        .args(CHILD)
        .args([
            "--follows",
            "older",
            "--file",
            "cards/work/cards/demo/next.md",
        ])
        .output()
        .unwrap();
    let err = text(&out).1;
    assert!(
        !out.status.success() && err.contains("queued older-stopped-7 on main"),
        "{err}"
    );
    assert_eq!(sh(&repo, &["rev-parse", "main"]), tip);
    assert!(requests(&api, "/register").is_empty());
}
