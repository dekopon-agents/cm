use super::*;
use repositories::card_view;

const PATH: &str = "store/factory/cards/demo/z-combo.md";
const WRITE: &str = "/supersede";

fn rig() -> Rig {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("other", "codex-exec", "model-b", "high"),
    ]);
    token(&rig.path("tokens"), "demo", "combinator", None);
    rig.settings(&(default_harnesses() + "\n[lanes.build]\ncombine = true\n"));
    rig
}

fn file(id: &str) -> String {
    let importance = match id {
        "z" => "**Importance:** Should work.\n",
        "x" | "y" => "Importance: curiosity.\n",
        _ => "",
    };
    format!(
        "+++\nname = 'cmrn:demo:card/{id}'\ntitle = 'Do {id}'\nclasses = ['change', '{id}']\nrepo = 'o/r'\nrelies_on = []\n+++\n\n{importance}Do {id}.\n\n## Acceptance\n\nKeep {id}.\n"
    )
}

struct Queue {
    service: Api,
    queue: Value,
    board: Value,
    views: Value,
    tip: String,
}

impl Queue {
    fn new(rig: &Rig, ids: &[&str], first: &str) -> Self {
        let files: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                (
                    format!("drafts/{id}.md"),
                    if i == 0 { first.to_owned() } else { file(id) },
                )
            })
            .collect();
        let paths: Vec<_> = files
            .iter()
            .map(|(p, t)| (p.as_str(), t.as_str()))
            .collect();
        let tip = commit(&rig.path("cards/work"), &paths, "Register the parts");
        let service = rig.basic(vec![lane("build", &[], 0, 0)]);
        let mut queue: Value = serde_json::from_str(&queue("build", ids)).unwrap();
        let mut views = json!({});
        for (row, (_, text)) in queue["cards"].as_array_mut().unwrap().iter_mut().zip(files) {
            row["claimable"] = json!(false);
            row["hold"] = json!({"kind":"full"});
            let id = row["card"].as_str().unwrap();
            let pre = format!("{id}~pre~1");
            let pin =
                json!({"reference":format!("cmrn:demo:card/{id}@{tip}"),"hash":sha256(&text)});
            views[id] = card_view(
                id,
                "build",
                "work",
                json!({
                    "kind":"work","file":pin,"pin":1,"moves":0,"commits":[tip],"relies_on":[],"preflight":pre
                }),
            );
            let mut gate = card_view(
                &pre,
                "screen",
                "preflight",
                json!({"kind":"preflight","pin":1}),
            );
            gate["line"]["subject"] = json!(id);
            gate["line"]["state"] = json!("shipped");
            gate["detail"]["standing"] =
                json!({"kind":"judged","verdict":"accept","commit":"base"});
            gate["history"] = json!([{"seq":2,"actor":"judge","at":1,"verb":"verdict",
                "event":{"verb":"verdict","card":pre,"generation":1,"verdict":"accept",
                "findings":[{"row":"new","text":"Enough.\nsize: tiny\n"}]}}]);
            views[&pre] = gate;
        }
        let mut board = board(json!([]));
        let mut names = ids.to_vec();
        names.sort();
        board["cards"] = names.iter().map(|id| views[*id]["line"].clone()).collect();
        Self {
            service,
            queue,
            board,
            views,
            tip,
        }
    }

    fn two(rig: &Rig) -> Self {
        Self::new(rig, &["z", "a"], &file("z"))
    }

    fn checked(&mut self) {
        let a = &mut self.views["a"];
        a["detail"]["role"]
            .as_object_mut()
            .unwrap()
            .remove("preflight");
        a["history"] = json!([{"seq":1,"at":1,"actor":"plan","verb":"create",
            "event":{"verb":"create","file":a["detail"]["role"]["file"],"lane":"build",
            "checked":{"check":"draft","base":"base","findings":[{"row":"new","text":"size: tiny"}]}}}]);
    }

    fn worker(&mut self) {
        self.service.demand["lanes"]
            .as_array_mut()
            .unwrap()
            .push(lane("other", &["work"], 1, 0));
    }

    fn serve(self, then: Then) -> StandIn {
        let taken = RefCell::new(None);
        StandIn::start_with(move |req, _| {
            let path = req.path.split('?').next().unwrap();
            if matches!(then, Then::Unavailable(route) if path == route) {
                return (503, "try again".to_owned()).into();
            }
            if let Then::Redirect(route, to) = &then
                && path.ends_with(route)
            {
                return Reply::Redirect(307, to.clone());
            }
            let answer = if path.ends_with(WRITE) {
                if matches!(then, Then::Claimed) {
                    return (409, problem("not_planned", "a has been claimed")).into();
                }
                let body = req.json();
                let card = path.split('/').nth(5).unwrap();
                let repeated = taken.borrow().is_some();
                if let Some(first) = taken.replace(Some(body.clone())) {
                    assert_eq!(first, body);
                } else if matches!(then, Then::Lost) {
                    return Reply::Disconnect;
                }
                let opened = if repeated {
                    vec![]
                } else {
                    vec![format!("{card}~pre~1")]
                };
                json!({"repeated":repeated,"opened":opened,"receipt":{
                    "kind":"superseded","card":card,"replaced":body["replaces"],"waiting":[]}})
            } else if path == BOARD {
                self.board.clone()
            } else if path.ends_with("/build/queue") {
                if taken.borrow().is_some() {
                    json!({"lane":"build","cards":[]})
                } else {
                    self.queue.clone()
                }
            } else if let Some(card) = path.strip_prefix("/v1/epochs/demo/cards/") {
                self.views[card].clone()
            } else {
                return self.service.answer(req).into();
            };
            (200, answer.to_string()).into()
        })
    }
}

enum Then {
    Accepted,
    Claimed,
    Lost,
    Unavailable(&'static str),
    Redirect(&'static str, String),
}

fn pass(rig: &Rig, api: &StandIn) -> String {
    let next = requests(api, UNREGISTERED).len() + 1;
    let runner = rig.run(api, "60");
    calls(api, UNREGISTERED, next);
    text(&runner.stop()).1
}

fn main_tip(rig: &Rig) -> String {
    sh(&rig.path("cards/origin.git"), &["rev-parse", "main"])
}

fn pending(rig: &Rig, api: &StandIn) -> PathBuf {
    rig.path("state/cm/demo/combine")
        .join(sha256(&api.url))
        .join("pending.json")
}

fn point_to(rig: &Rig, api: &StandIn) {
    fs::create_dir_all(rig.path("config/cm")).unwrap();
    fs::write(
        rig.path("config/cm/config.toml"),
        format!("api = '{}'", api.url),
    )
    .unwrap();
}

fn configured_loop(rig: &Rig, api: &StandIn) -> Runner {
    let mut command = rig.cmd(api);
    command
        .env_remove("CM_API")
        .env("XDG_CONFIG_HOME", rig.path("config"));
    rig.run_with(command, "60")
}

#[test]
fn switch_during_demand_skips_join() {
    switch_during(DEMAND, false);
}

#[test]
fn switch_after_the_board_request_skips_join() {
    switch_during(BOARD, false);
}

#[test]
fn switching_back_during_the_demand_retry_skips_join() {
    switch_during(DEMAND, true);
}

#[test]
fn switching_back_during_the_board_retry_skips_join() {
    switch_during(BOARD, true);
}

fn switch_during(route: &'static str, retry: bool) {
    let rig = rig();
    let response = if retry {
        Then::Unavailable(route)
    } else {
        Then::Claimed
    };
    let original = Queue::new(&rig, &["x", "y"], &file("x")).serve(response);
    let scene = Queue::two(&rig);
    let tip = scene.tip.clone();
    let pins = ["z", "a"].map(|id| scene.views[id]["detail"]["role"]["file"].clone());
    let other = scene.serve(Then::Accepted);
    other.quota();

    point_to(&rig, &original);
    let held = original.hold(1, move |r| r.path == route);
    let runner = configured_loop(&rig, &original);
    calls(&original, route, 1);
    point_to(&rig, &other);
    let second = retry.then(|| other.hold(1, move |r| r.path == route));
    held.send(()).unwrap();
    if let Some(second) = second {
        // Only the successful retry came from the other API.
        calls(&other, route, 1);
        point_to(&rig, &original);
        second.send(()).unwrap();
        calls(&original, UNREGISTERED, 1);
    } else {
        calls(&other, UNREGISTERED, 1);
    }
    let log = text(&runner.stop()).1;
    if route == DEMAND && !retry {
        assert_eq!(requests(&other, BOARD).len(), 1, "{log}");
    }
    for api in [&original, &other] {
        assert!(requests(api, WRITE).is_empty(), "{log}");
        assert!(!pending(&rig, api).try_exists().unwrap());
    }
    assert_eq!(main_tip(&rig), tip);

    point_to(&rig, &other);
    let next = requests(&other, UNREGISTERED).len() + 1;
    let runner = configured_loop(&rig, &other);
    calls(&other, UNREGISTERED, next);
    let log = text(&runner.stop()).1;
    assert!(requests(&original, WRITE).is_empty(), "{log}");
    let sent = requests(&other, WRITE);
    assert_eq!(sent.len(), 1, "{log}");
    assert_eq!(sent[0].json()["replaces"], json!(pins));
    assert_eq!(sent[0].json()["file"]["commit"], main_tip(&rig));
}

#[test]
fn all_queues_cards_and_preflights_use_the_registration_reader() {
    let rig = rig();
    rig.settings(
        &(default_harnesses() + "\n[lanes.build]\ncombine = true\n[lanes.other]\ncombine = true\n"),
    );
    let mut scene = Queue::two(&rig);
    scene.service.demand["lanes"]
        .as_array_mut()
        .unwrap()
        .insert(0, lane("other", &[], 0, 0));
    let original = scene.serve(Then::Accepted);
    let other = Queue::new(&rig, &["x", "y"], &file("x")).serve(Then::Claimed);
    point_to(&rig, &original);
    let held = original.hold(1, |r| r.path.ends_with("/other/queue"));
    let runner = configured_loop(&rig, &original);
    calls(&original, "/other/queue", 1);
    point_to(&rig, &other);
    held.send(()).unwrap();
    calls(&original, UNREGISTERED, 1);
    let log = text(&runner.stop()).1;
    assert!(requests(&other, "/queue").is_empty(), "{log}");
    assert!(requests(&other, WRITE).is_empty(), "{log}");
    assert_eq!(requests(&original, "/z-combo/supersede").len(), 1, "{log}");
}

fn redirected_read(route: &'static str) {
    let rig = rig();
    let scene = Queue::two(&rig);
    let tip = scene.tip.clone();
    // A public redirect target can answer even after the client drops authorization.
    let answer = match route {
        DEMAND => &scene.service.demand,
        BOARD => &scene.board,
        "/build/queue" => &scene.queue,
        _ => &scene.views[route.strip_prefix("/cards/").unwrap()],
    }
    .to_string();
    let other = StandIn::start(move |_, _| (200, answer.clone()));
    let api = scene.serve(Then::Redirect(route, other.url.clone()));
    let runner = rig.run(&api, "60");
    // Failed demand skips registration. The daily archive still runs.
    calls(&api, ARCHIVE, 1);
    let log = text(&runner.stop()).1;
    let sent = requests(&api, route);
    assert_eq!(sent.len(), 1, "{log}");
    assert_eq!(sent[0].header("cm-session"), None);
    assert_eq!(sent[0].header("traceparent"), None);
    assert!(requests(&api, WRITE).is_empty(), "{log}");
    assert!(other.requests().is_empty(), "{log}");
    assert_eq!(main_tip(&rig), tip);
    assert!(!pending(&rig, &api).try_exists().unwrap());
}

#[test]
fn redirected_demand_skips_join() {
    redirected_read(DEMAND);
}

#[test]
fn redirected_board_skips_join() {
    redirected_read(BOARD);
}

#[test]
fn redirected_queue_skips_join() {
    redirected_read("/build/queue");
}

#[test]
fn redirected_card_skips_join() {
    redirected_read("/cards/z");
}

#[test]
fn redirected_preflight_skips_join() {
    redirected_read("/cards/z~pre~1");
}

#[test]
fn redirected_supersede_keeps_the_body_private_on_send_and_replay() {
    let rig = rig();
    let other = StandIn::start(|_, _| (503, "unavailable"));
    let api = Queue::two(&rig).serve(Then::Redirect(WRITE, other.url.clone()));
    pass(&rig, &api);
    let tip = main_tip(&rig);
    let before = api.requests().len();
    rig.settings(&default_harnesses());
    pass(&rig, &api);
    let sent = requests(&api, WRITE);
    assert_eq!(sent.len(), 2);
    for request in &sent {
        assert_eq!(request.header("cm-session"), None);
        assert_eq!(request.header("traceparent"), None);
    }
    assert!(api.requests()[before].path.ends_with(WRITE));
    assert_eq!(sent[0].body, sent[1].body);
    assert!(other.requests().is_empty());
    assert!(pending(&rig, &api).try_exists().unwrap());
    assert_eq!(main_tip(&rig), tip);
}

#[test]
fn redirected_push_cannot_publish_to_a_fork() {
    fork_push(false);
}

#[test]
fn redirected_push_cannot_add_a_second_destination() {
    fork_push(true);
}

fn fork_push(also_origin: bool) {
    let rig = rig();
    let scene = Queue::two(&rig);
    let tip = scene.tip.clone();
    let api = scene.serve(Then::Accepted);
    sh(
        &rig.path("cards"),
        &["clone", "--bare", "origin.git", "fork.git"],
    );
    let fork = rig.path("cards/fork.git");
    let work = rig.path("cards/work");
    if also_origin {
        let origin = sh(&work, &["remote", "get-url", "origin"]);
        sh(
            &work,
            &["config", "--add", "remote.origin.pushurl", &origin],
        );
    }
    sh(
        &work,
        &[
            "config",
            "--add",
            "remote.origin.pushurl",
            fork.to_str().unwrap(),
        ],
    );
    let log = pass(&rig, &api);
    assert_eq!(sh(&fork, &["rev-parse", "main"]), tip, "{log}");
    assert_eq!(main_tip(&rig), tip);
    assert!(requests(&api, WRITE).is_empty());
    assert!(!pending(&rig, &api).try_exists().unwrap());
    assert!(log.contains("shared fetch and push URL"), "{log}");
}

#[test]
fn the_first_pair_in_queue_order_keeps_both_pinned_texts() {
    let rig = rig();
    let scene = Queue::new(&rig, &["z", "x", "y", "a"], &file("z"));
    let pins = ["z", "a"].map(|id| scene.views[id]["detail"]["role"]["file"].clone());
    let tip = commit(
        &rig.path("cards/work"),
        &[("drafts/z.md", "later text")],
        "Edit z",
    );
    let api = scene.serve(Then::Accepted);
    let log = pass(&rig, &api);
    let sent = requests(&api, WRITE);
    assert_eq!(sent.len(), 1, "{log}");
    assert!(sent[0].path.ends_with("/z-combo/supersede"));
    assert_eq!(sent[0].claims()["scopes"], scopes("combinator"));
    assert_eq!(sent[0].claims()["sub"], "combinator");
    for req in api
        .requests()
        .iter()
        .filter(|r| r.path.contains("/cards/") && r.method == "GET" || r.path.ends_with("/queue"))
    {
        assert_eq!(req.claims()["sub"], "read");
    }
    let body = sent[0].json();
    assert_eq!(body["lane"], "build");
    assert_eq!(body["replaces"], json!(pins));
    assert!(body.get("follows").is_none());
    let origin = rig.path("cards/origin.git");
    assert_eq!(sh(&origin, &["rev-parse", "main^"]), tip);
    assert_eq!(sh(&origin, &["diff", "--name-only", "main^", "main"]), PATH);
    let text = body["file"]["text"].as_str().unwrap();
    assert_eq!(
        body["file"],
        json!({"text":text,"path":PATH,"commit":main_tip(&rig),"hash":sha256(text)})
    );
    assert_eq!(
        sh(&origin, &["show", &format!("main:{PATH}")]),
        text.trim_end()
    );
    let (header, parts) = text
        .strip_prefix("+++\n")
        .unwrap()
        .split_once("\n+++\n")
        .unwrap();
    let header: toml::Value = toml::from_str(header).unwrap();
    assert_eq!(header["name"].as_str(), Some("cmrn:demo:card/z-combo"));
    assert_eq!(header["repo"].as_str(), Some("o/r"));
    assert_eq!(
        serde_json::to_value(&header["classes"]).unwrap(),
        json!(["a", "change", "z"])
    );
    assert_eq!(
        serde_json::to_value(&header["replaces"]).unwrap(),
        json!(["z", "a"])
    );
    assert!(parts.starts_with("\nImportance: should work.\n\nA declared combo of 2 parts."));
    assert!(parts.contains("Each part's acceptance still stands."));
    assert!(parts.contains(&format!("## z\n\n{}\n\n## a\n\n{}", file("z"), file("a"))));
    assert_eq!(log.matches("joined z and a as z-combo").count(), 1, "{log}");
}

#[test]
fn a_covering_draft_check_counts() {
    let rig = rig();
    let mut scene = Queue::two(&rig);
    scene.checked();
    let pins = ["z", "a"].map(|id| scene.views[id]["detail"]["role"]["file"].clone());
    let api = scene.serve(Then::Accepted);
    let log = pass(&rig, &api);
    let sent = requests(&api, WRITE);
    assert_eq!(sent.len(), 1, "{log}");
    assert_eq!(sent[0].json()["replaces"], json!(pins));
    assert_eq!(sent[0].json()["file"]["commit"], main_tip(&rig));
    assert_eq!(sent[0].claims()["scopes"], scopes("combinator"));
}

fn untouched(rig: &Rig, scene: Queue) -> StandIn {
    let tip = scene.tip.clone();
    let api = scene.serve(Then::Accepted);
    let log = pass(rig, &api);
    assert!(requests(&api, WRITE).is_empty(), "{log}");
    assert_eq!(main_tip(rig), tip);
    assert!(!log.contains("cm run: combine:"), "{log}");
    api
}

#[test]
fn opt_in_is_required() {
    let rig = rig();
    rig.settings(&default_harnesses());
    let api = untouched(&rig, Queue::two(&rig));
    assert!(requests(&api, "/build/queue").is_empty());
}

#[test]
fn a_free_slot_leaves_the_queue_alone() {
    let rig = rig();
    let mut scene = Queue::two(&rig);
    scene.service.demand["lanes"][0]["capacity_left"] = json!(1);
    let api = untouched(&rig, scene);
    assert!(requests(&api, "/build/queue").is_empty());
}

#[test]
fn a_single_tiny_card_waits() {
    let rig = rig();
    let api = untouched(&rig, Queue::new(&rig, &["z"], &file("z")));
    assert!(requests(&api, "/cards/z").is_empty());
}

macro_rules! exclude {
    ($name:ident, $s:ident, $change:expr) => {
        #[test]
        fn $name() {
            let rig = rig();
            let mut $s = Queue::two(&rig);
            $change;
            untouched(&rig, $s);
        }
    };
}

exclude!(
    previous_claim,
    s,
    s.views["a"]["history"] = json!([
        claim_event(1, "build", 1, &json!("start"), "a", 1),
        release_event(2, 2, "a", 1)
    ])
);
exclude!(
    later_version,
    s,
    s.views["a"]["detail"]["version"] = json!(2)
);
exclude!(
    waits_for_another,
    s,
    s.board["cards"][0]["waits_on"] = json!([{"card":"x","lane":"other"}])
);
exclude!(another_waits_on_it, s, {
    let board = s.board["cards"].as_array_mut().unwrap();
    board.push(
        json!({"card":"x","lane":"other","state":"planned","stale":[],
        "waits_on":[{"card":"A","lane":"build"}]}),
    );
});
exclude!(
    different_hold,
    s,
    s.queue["cards"][0]["hold"] = json!({"kind":"preflight"})
);
exclude!(
    larger,
    s,
    s.views["a~pre~1"]["history"][0]["event"]["findings"][0]["text"] = json!("size: medium")
);
exclude!(
    no_size_line,
    s,
    s.views["a~pre~1"]["history"][0]["event"]["findings"][0]["text"] = json!("Perhaps size: tiny")
);
exclude!(refused, s, {
    s.views["a~pre~1"]["detail"]["standing"]["verdict"] = json!("fix");
    s.views["a~pre~1"]["history"][0]["event"]["verdict"] = json!("fix");
});
exclude!(
    a_verdict_on_an_earlier_pin,
    s,
    s.views["a"]["detail"]["role"]["pin"] = json!(2)
);
exclude!(a_check_on_an_earlier_commit, s, {
    s.checked();
    s.views["a"]["history"][0]["event"]["file"]["reference"] = json!("cmrn:demo:card/a@old");
});
exclude!(a_check_on_other_bytes, s, {
    s.checked();
    s.views["a"]["history"][0]["event"]["file"]["hash"] = json!("old");
});

macro_rules! header {
    ($name:ident, $from:expr, $to:expr) => {
        #[test]
        fn $name() {
            let rig = rig();
            let z = file("z").replace($from, $to);
            untouched(&rig, Queue::new(&rig, &["z", "a"], &z));
        }
    };
}

header!(another_repository, "o/r", "o/s");
header!(another_importance, "Should work", "cheap guard");
header!(follows, "relies_on = []", "follows = 'alpha'");
header!(adopt, "relies_on = []", "adopt = ['beta']");
header!(model, "relies_on = []", "model = 'fast'");
header!(replaces, "relies_on = []", "replaces = ['beta','gamma']");

#[test]
fn a_claim_wins_once_and_other_workers_start() {
    let rig = rig();
    let mut scene = Queue::two(&rig);
    scene.worker();
    let api = scene.serve(Then::Claimed);
    let runner = rig.run(&api, "60");
    calls(&api, UNREGISTERED, 1);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert!(log.contains("a has been claimed"), "{log}");
    let tip = main_tip(&rig);
    pass(&rig, &api);
    assert_eq!(main_tip(&rig), tip);
    assert_eq!(requests(&api, WRITE).len(), 1);
    assert!(requests(&api, "/register").is_empty());
    assert_eq!(requests(&api, "/claims")[0].json()["card"], "work");
    assert_eq!(
        api.writes()
            .iter()
            .filter(|r| r.path.contains("/cards/"))
            .count(),
        1
    );
}

#[test]
fn an_occupied_name_is_left_alone_and_the_next_pair_can_join() {
    let rig = rig();
    let scene = Queue::new(&rig, &["z", "a", "b"], &file("z"));
    commit(
        &rig.path("cards/work"),
        &[(PATH, "unrelated")],
        "Reserve a name",
    );
    let api = scene.serve(Then::Accepted);
    let log = pass(&rig, &api);
    assert_eq!(requests(&api, "/a-combo/supersede").len(), 1, "{log}");
    assert_eq!(
        sh(
            &rig.path("cards/origin.git"),
            &["show", &format!("main:{PATH}")]
        ),
        "unrelated"
    );
}

#[test]
fn a_lost_answer_is_replayed_before_demand_after_restart() {
    replay(Then::Lost);
}

#[test]
fn a_lost_answer_is_replayed_only_to_the_original_api() {
    let rig = rig();
    let original = Queue::two(&rig).serve(Then::Lost);
    let other = Queue::new(&rig, &["b", "c"], &file("b")).serve(Then::Claimed);
    pass(&rig, &original);
    assert_eq!(requests(&original, WRITE).len(), 1);
    rig.settings(&default_harnesses());
    pass(&rig, &other);
    assert!(requests(&other, WRITE).is_empty());

    let before = original.requests().len();
    pass(&rig, &original);
    let sent = requests(&original, WRITE);
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].body, sent[1].body);
    assert!(original.requests()[before].path.ends_with(WRITE));
}

#[test]
fn a_pending_request_is_private_while_awaiting_the_answer() {
    let rig = rig();
    let api = Queue::two(&rig).serve(Then::Accepted);
    let _held = api.hold(1, |r| r.path.ends_with(WRITE));
    let _runner = rig.run(&api, "60");
    calls(&api, WRITE, 1);
    let path = pending(&rig, &api);
    let pending: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(pending["body"], requests(&api, WRITE)[0].json());
    assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
}

#[test]
fn a_pending_request_does_not_lock_another_api() {
    let rig = rig();
    let original = Queue::two(&rig).serve(Then::Accepted);
    let other = Queue::new(&rig, &["b", "c"], &file("b")).serve(Then::Accepted);
    let _held = original.hold(1, |r| r.path.ends_with(WRITE));
    let _runner = rig.run(&original, "60");
    calls(&original, WRITE, 1);
    let log = pass(&rig, &other);
    assert_eq!(requests(&other, "/b-combo/supersede").len(), 1, "{log}");
}

#[test]
fn killed_after_push_leaves_an_unregistered_file() {
    let rig = rig();
    let api = Queue::two(&rig).serve(Then::Accepted);
    let command = rig.git_wrapper(
        &api,
        r#"
case " $* " in
    *" push "*) "$CM_TEST_REAL_GIT" "$@" || exit 1
                kill -KILL "$PPID"
                exit 1 ;;
esac
"#,
    );
    let out = rig.run_with(command, "60").output();
    assert!(!out.status.success());
    fs::remove_file(rig.path("bin/git")).unwrap();
    let tip = main_tip(&rig);
    let combo = sh(
        &rig.path("cards/origin.git"),
        &["show", &format!("main:{PATH}")],
    );
    assert!(combo.contains("replaces"));
    pass(&rig, &api);
    assert_eq!(main_tip(&rig), tip);
    assert!(requests(&api, WRITE).is_empty());
    assert!(requests(&api, "/register").is_empty());
}

#[test]
fn killed_while_waiting_for_the_answer() {
    replay(Then::Accepted);
}

fn replay(then: Then) {
    let rig = rig();
    let kill = matches!(then, Then::Accepted);
    let api = Queue::two(&rig).serve(then);
    if kill {
        let _held = api.hold(1, |r| r.path.ends_with(WRITE));
        let runner = rig.run(&api, "60");
        calls(&api, WRITE, 1);
        pass(&rig, &api);
        assert_eq!(requests(&api, WRITE).len(), 1);
        drop(runner);
    } else {
        pass(&rig, &api);
    }
    let tip = main_tip(&rig);
    let before = api.requests().len();
    let log = pass(&rig, &api);
    let sent = requests(&api, WRITE);
    assert_eq!(sent.len(), 2, "{log}");
    assert_eq!(sent[0].path, sent[1].path);
    assert_eq!(sent[0].body, sent[1].body);
    assert!(api.requests()[before].path.ends_with(WRITE));
    assert!(log.contains("joined z and a as z-combo"), "{log}");
    pass(&rig, &api);
    assert_eq!(requests(&api, WRITE).len(), 2);
    assert_eq!(main_tip(&rig), tip);
    assert!(requests(&api, "/register").is_empty());
}

#[test]
fn missing_token_is_said_once_while_workers_continue() {
    let rig = rig();
    fs::remove_file(rig.path("tokens/demo/@combinator.jwt")).unwrap();
    let mut scene = Queue::two(&rig);
    scene.worker();
    let tip = scene.tip.clone();
    let api = scene.serve(Then::Accepted);
    let runner = rig.run(&api, "1");
    calls(&api, UNREGISTERED, 2);
    calls(&api, "/asks", 1);
    let log = text(&runner.stop()).1;
    assert_eq!(log.matches("@combinator.jwt").count(), 1, "{log}");
    assert!(requests(&api, WRITE).is_empty());
    assert_eq!(main_tip(&rig), tip);
}

#[test]
fn check_accepts_only_booleans() {
    let rig = rig();
    let api = rig.basic(vec![]).serve();
    for value in ["true", "false", "'true'", "1"] {
        rig.settings(&format!(
            "{}\n[lanes.build]\ncombine = {value}",
            default_harnesses()
        ));
        let out = rig
            .run_with_args(rig.cmd(&api), "60", &["--check"])
            .output();
        assert_eq!(
            out.status.success(),
            matches!(value, "true" | "false"),
            "{:?}",
            text(&out)
        );
        if !out.status.success() {
            assert!(text(&out).1.contains("boolean"), "{:?}", text(&out));
        }
    }
    assert!(api.requests().is_empty());
}
