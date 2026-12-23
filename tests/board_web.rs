//! `cm board --web` against a stand-in API, and the page's script against a stand-in browser.

#![allow(clippy::disallowed_methods)]

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard};

use common::{StandIn, cm_command, problem, token};
use serde_json::{Value, json};

/// One made-up epoch, as the API holds it.
struct Epoch {
    lineage: &'static str,
    lanes: Vec<Value>,
    cards: Vec<Value>,
    /// The cards whose `get_card` fails.
    broken: Vec<&'static str>,
    events: Vec<Value>,
    refused: bool,
    ship_notes: Vec<Value>,
}

fn line(card: &str, lane: &str, state: &str) -> Value {
    json!({"card": card, "lane": lane, "state": state, "stale": [], "waits_on": []})
}

fn on(mut line: Value, subject: &str) -> Value {
    line["subject"] = json!(subject);
    line
}

fn waits(mut line: Value, on: &[(&str, &str)]) -> Value {
    let on = on.iter().map(|(c, l)| json!({"card": c, "lane": l}));
    line["waits_on"] = on.collect();
    line
}

fn finished(line: &Value) -> bool {
    line["state"] == "shipped" || line["state"] == "cancelled"
}

impl Epoch {
    fn new(lanes: &[&str], cards: Vec<Value>) -> Self {
        let mut epoch = Self {
            lineage: "one",
            lanes: (lanes.iter())
                .map(|lane| json!({"lane": lane, "paused": false}))
                .collect(),
            cards: Vec::new(),
            broken: Vec::new(),
            events: Vec::new(),
            refused: false,
            ship_notes: Vec::new(),
        };
        for card in cards {
            epoch.open(card);
        }
        epoch
    }

    fn event(&mut self, verb: &str, opened: Value) {
        let seq = self.events.len() + 1;
        self.events
            .push(json!({"seq": seq, "at": seq, "actor": "x", "verb": verb, "opened": opened}));
    }

    fn open(&mut self, card: Value) {
        self.event("create", json!([card["card"]]));
        self.cards.push(card);
    }

    fn set(&mut self, card: &str, state: &str) {
        let found = self.cards.iter_mut().find(|c| c["card"] == card);
        found.unwrap()["state"] = json!(state);
    }

    fn answer(&self, path: &str, query: &str) -> Value {
        if path == "events" {
            let known = format!("lineage={}", self.lineage);
            let after = match query.contains(&known) {
                true => query.split('&').find_map(|q| q.strip_prefix("after=")),
                false => None,
            };
            let from: usize = after.map_or(0, |after| after.parse().unwrap());
            return json!({"lineage": self.lineage, "entries": self.events[from..],
                "page": if after.is_some() { "after" } else { "all" }});
        }
        if path == "board" {
            let cost = json!({"input_tokens": 0, "output_tokens": 0, "cached_input_tokens": 0, "unknown": 0});
            let live: Vec<_> = self.cards.iter().filter(|c| !finished(c)).collect();
            return json!({"cards": live, "lanes": self.lanes, "forces": 0, "preflight_rejections": 0,
                "costs": {"work": cost, "gate": cost, "preflight": cost, "triage": cost, "waste": cost}});
        }
        let name = path.strip_prefix("cards/").unwrap();
        let line = self.cards.iter().find(|c| c["card"] == name).unwrap();
        let mut view = json!({"line": line, "history": [], "lineage": self.lineage, "detail": {
            "generation": 1, "submissions": 1, "edits": 0, "notes": [],
            "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
            "seat": {"band": "work", "position": 1},
            "role": {"kind": "work", "commits": [], "moves": 0, "pin": 1, "relies_on": [],
                "file": {"hash": "00", "reference": "file"}},
            "standing": {"kind": "cancelled"}}});
        if line["lane"] == "ship" {
            view["detail"]["notes"] = json!(self.ship_notes);
            view["detail"]["role"] = json!({"kind":"after","gate":"land","stage":1,"submission":1,
                "read":{"kind":"commit","commit":"feedface00"},"pin":1,"moves":0});
            view["detail"]["standing"] = if finished(line) {
                json!({"kind":"judged","verdict":"accept"})
            } else {
                json!({"kind":"planned"})
            };
        }
        view
    }
}

/// `cm board --web` running against the epochs, which a test changes as it goes.
struct Rig {
    epochs: Arc<Mutex<BTreeMap<String, Epoch>>>,
    tokens: tempfile::TempDir,
    api: StandIn,
    host: String,
    cm: Child,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.cm.kill();
        let _ = self.cm.wait();
    }
}

impl Rig {
    fn new(epochs: Vec<(&str, Epoch)>) -> Self {
        let tokens = tempfile::tempdir().unwrap();
        for (name, _) in &epochs {
            token(tokens.path(), name, "read", None);
        }
        let epochs = epochs.into_iter().map(|(n, e)| (n.to_owned(), e));
        let epochs = Arc::new(Mutex::new(epochs.collect::<BTreeMap<_, _>>()));
        let held = epochs.clone();
        let api = StandIn::start(move |req, _| {
            assert_eq!(req.method, "GET");
            let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
            let rest = path.strip_prefix("/v1/epochs/").unwrap();
            let (epoch, path) = rest.split_once('/').unwrap();
            let epochs = held.lock().unwrap();
            let epoch = &epochs[epoch];
            let broken = epoch.refused || epoch.broken.iter().any(|b| path == format!("cards/{b}"));
            match broken {
                true => (403, problem("wrong_scope", "not with this token")),
                false => (200, epoch.answer(path, query).to_string()),
            }
        });
        let mut cm = cm_command()
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", tokens.path())
            .args(["board", "--web"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut address = String::new();
        BufReader::new(cm.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let host = address.trim().strip_prefix("http://").unwrap();
        let host = host.strip_suffix('/').unwrap().to_owned();
        assert!(host.starts_with("127.0.0.1:"), "{host}");
        Self {
            epochs,
            tokens,
            api,
            host,
            cm,
        }
    }

    /// The whole answer to one request, its head included.
    fn send(&self, method: &str, path: &str, hosts: &[&str]) -> String {
        let mut stream = TcpStream::connect(&self.host).unwrap();
        let hosts: String = hosts.iter().map(|h| format!("Host: {h}\r\n")).collect();
        write!(stream, "{method} {path} HTTP/1.1\r\n{hosts}\r\n").unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    }

    fn refresh(&self) -> Value {
        let answer = self.send("GET", "/board.json", &[&self.host]);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    fn epoch(&self, name: &str) -> MutexGuard<'_, BTreeMap<String, Epoch>> {
        let epochs = self.epochs.lock().unwrap();
        assert!(epochs.contains_key(name));
        epochs
    }

    fn change(&self, name: &str, change: impl FnOnce(&mut Epoch)) {
        change(self.epoch(name).get_mut(name).unwrap());
    }

    fn asked_for(&self, path: &str) -> usize {
        let requests = self.api.requests();
        requests.iter().filter(|r| r.path.contains(path)).count()
    }
}

fn find<'a>(list: &'a Value, key: &str, name: &str) -> &'a Value {
    let mut items = list.as_array().unwrap().iter();
    items
        .find(|item| item[key] == name)
        .unwrap_or_else(|| panic!("no {name} in {list}"))
}

fn names(list: &Value, key: &str) -> Vec<String> {
    let items = list.as_array().unwrap().iter();
    items.map(|i| i[key].as_str().unwrap().to_owned()).collect()
}

fn tally(shipped: u64, cancelled: u64, under_way: u64, waiting: u64) -> Value {
    json!({"shipped": shipped, "cancelled": cancelled, "under_way": under_way, "waiting": waiting})
}

/// A garden with one of everything, and a kitchen with a single card.
fn garden() -> Epoch {
    let mut lane_bug = line("review~fault~1", "owner", "planned");
    lane_bug["subject_lane"] = json!("review");
    let mut garden = Epoch::new(
        &["build", "review", "mac", "owner"],
        vec![
            line("dig", "build", "shipped"),
            on(line("dig~review~1", "review", "shipped"), "dig"),
            // Its bug card said `replace`: no cancel is in the events.
            line("fence", "build", "cancelled"),
            on(line("fence~bug~1", "owner", "shipped"), "fence"),
            line("plant", "build", "submitted"),
            on(line("PLANT~review~1", "review", "working"), "plant"),
            // A child card has a `~` too, and people asked for it.
            line("plant~seeds", "build", "working"),
            waits(
                line("water", "build", "planned"),
                &[("water~review~1~bug~1", "owner"), ("prune", "mac")],
            ),
            on(line("water~review~1", "review", "planned"), "water"),
            on(
                line("water~review~1~bug~1", "owner", "planned"),
                "water~review~1",
            ),
            line("prune", "mac", "planned"),
            lane_bug,
        ],
    );
    garden.event("submit", json!([]));
    garden.events.last_mut().unwrap()["event"] = json!({"verb": "submit", "card": "fence~bug~1",
        "generation": 1, "result": "replace", "adopts": [], "revision": {"kind": "commit", "commit": "ff"}});
    garden.lanes[1]["paused"] = json!(true);
    garden
}

fn kitchen() -> Epoch {
    Epoch::new(&["build"], vec![line("soup", "build", "planned")])
}

#[test]
fn two_epochs_show_their_lanes_waits_and_counts() {
    let rig = Rig::new(vec![("garden", garden()), ("kitchen", kitchen())]);
    let answer = rig.refresh();
    assert_eq!(names(&answer["epochs"], "epoch"), ["garden", "kitchen"]);
    assert_eq!(answer["problem"], Value::Null);

    let kitchen = &find(&answer["epochs"], "epoch", "kitchen")["last"];
    assert_eq!(kitchen["asked"], tally(0, 0, 0, 1));
    assert_eq!(kitchen["made"], tally(0, 0, 0, 0));
    assert_eq!(names(&kitchen["lanes"][0]["cards"], "card"), ["soup"]);

    let garden = &find(&answer["epochs"], "epoch", "garden")["last"];
    // `fence` was ended by its bug card's `replace`, so it is cancelled and not shipped.
    assert_eq!(garden["asked"], tally(1, 1, 2, 2));
    assert_eq!(garden["made"], tally(2, 0, 1, 3));
    assert_eq!(garden["unread"], 0);

    let lanes = &garden["lanes"];
    assert_eq!(names(lanes, "lane"), ["owner", "mac", "build", "review"]);
    let build = find(lanes, "lane", "build");
    assert_eq!(build["paused"], false);
    assert_eq!(
        names(&build["cards"], "card"),
        ["plant", "plant~seeds", "water"]
    );
    let plant = find(&build["cards"], "card", "plant");
    assert_eq!(names(&plant["made"], "card"), ["PLANT~review~1"]);
    let water = find(&build["cards"], "card", "water");
    assert_eq!(
        water["waits_on"],
        json!([{"card": "water~review~1~bug~1", "lane": "owner"}, {"card": "prune", "lane": "mac"}])
    );
    // A bug on a gate is under the card the gate is for.
    assert_eq!(
        names(&water["made"], "card"),
        ["water~review~1", "water~review~1~bug~1"]
    );

    // What waits for a person is on that person's lane too.
    let owner = find(lanes, "lane", "owner");
    assert_eq!(
        names(&owner["made"], "card"),
        ["water~review~1~bug~1", "review~fault~1"]
    );
    assert_eq!(owner["elsewhere"], 0);
    assert_eq!(
        names(&find(lanes, "lane", "mac")["cards"], "card"),
        ["prune"]
    );

    // A paused lane says so, with the bug card filed on it.
    let review = find(lanes, "lane", "review");
    assert_eq!(review["paused"], true);
    assert_eq!(names(&review["made"], "card"), ["review~fault~1"]);
    assert_eq!(review["elsewhere"], 2);
}

#[test]
fn a_change_shows_at_the_next_refresh_and_a_finished_card_is_read_once() {
    let rig = Rig::new(vec![("garden", garden())]);
    rig.refresh();
    let reads = rig.asked_for("/cards/");
    assert_eq!(reads, 4);

    rig.change("garden", |garden| {
        garden.set("plant~seeds", "shipped");
        garden.open(line("rake", "build", "working"));
    });
    let answer = rig.refresh();
    let garden = &answer["epochs"][0]["last"];
    assert_eq!(garden["asked"], tally(2, 1, 2, 2));
    let build = find(&garden["lanes"], "lane", "build");
    assert_eq!(names(&build["cards"], "card"), ["plant", "water", "rake"]);
    assert_eq!(rig.asked_for("/cards/"), reads + 1);
    // Only the new events are fetched.
    assert_eq!(rig.asked_for("after=13"), 1);
    assert_eq!(rig.asked_for("lineage=one"), 1);

    // An epoch that gets a read token joins, and one that loses it leaves.
    let mut epochs = rig.epoch("garden");
    epochs.insert("kitchen".to_owned(), kitchen());
    drop(epochs);
    token(rig.tokens.path(), "kitchen", "read", None);
    std::fs::remove_file(rig.tokens.path().join("garden/read.jwt")).unwrap();
    assert_eq!(names(&rig.refresh()["epochs"], "epoch"), ["kitchen"]);
}

#[test]
fn a_restored_epoch_is_counted_afresh() {
    let rig = Rig::new(vec![("garden", garden())]);
    rig.refresh();
    rig.change("garden", |garden| {
        *garden = Epoch::new(&["build"], vec![line("dig", "build", "cancelled")]);
        garden.lineage = "two";
    });
    let garden = &rig.refresh()["epochs"][0]["last"];
    assert_eq!(garden["asked"], tally(0, 1, 0, 0));
    assert_eq!(garden["made"], tally(0, 0, 0, 0));
}

#[test]
fn an_unreadable_epoch_keeps_its_last_answer_and_hides_no_other() {
    let rig = Rig::new(vec![("garden", garden()), ("kitchen", kitchen())]);
    let before = rig.refresh();
    let before = find(&before["epochs"], "epoch", "garden");
    assert_eq!(before["problem"], Value::Null);
    assert!(before["last"]["at"].as_u64().unwrap() > 1_700_000_000);

    rig.change("garden", |garden| garden.refused = true);
    rig.change("kitchen", |kitchen| kitchen.set("soup", "working"));
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let answer = rig.refresh();
    let garden = find(&answer["epochs"], "epoch", "garden");
    let why = garden["problem"].as_str().unwrap();
    assert!(why.contains("not with this token"), "{why}");
    // The same answer, and the time it was read.
    assert_eq!(garden["last"], before["last"]);
    let kitchen = find(&answer["epochs"], "epoch", "kitchen");
    assert_eq!(kitchen["problem"], Value::Null);
    assert_eq!(kitchen["last"]["asked"], tally(0, 0, 1, 0));
    assert!(kitchen["last"]["at"].as_u64() > garden["last"]["at"].as_u64());

    rig.change("garden", |garden| garden.refused = false);
    let answer = rig.refresh();
    let garden = find(&answer["epochs"], "epoch", "garden");
    assert_eq!(garden["problem"], Value::Null);
    assert_eq!(garden["last"]["asked"], tally(1, 1, 2, 2));
}

#[test]
fn an_epoch_never_read_says_why() {
    let rig = Rig::new(vec![("garden", garden()), ("kitchen", kitchen())]);
    rig.change("garden", |garden| garden.refused = true);
    // A prune leaves one row in place of the events.
    rig.change("kitchen", |kitchen| {
        kitchen.events.clear();
        kitchen.event("prune", json!([]));
    });
    let answer = rig.refresh();
    for (name, why) in [("garden", "not with this token"), ("kitchen", "pruned")] {
        let epoch = find(&answer["epochs"], "epoch", name);
        assert_eq!(epoch["last"], Value::Null);
        assert!(epoch["problem"].as_str().unwrap().contains(why), "{epoch}");
    }
}

#[test]
fn a_finished_card_that_cannot_be_read_is_left_out_and_said() {
    let rig = Rig::new(vec![("garden", garden())]);
    rig.change("garden", |garden| garden.broken.push("dig"));
    let answer = rig.refresh();
    let garden = &answer["epochs"][0]["last"];
    assert_eq!(garden["asked"], tally(0, 1, 2, 2));
    assert_eq!(garden["unread"], 1);
    let why = garden["unread_problem"].as_str().unwrap();
    assert!(why.starts_with("dig: "), "{why}");
    // Others were read, so the page asks again at once. With none read it waits its turn.
    assert_eq!(answer["again"], true);
    assert_eq!(rig.refresh()["again"], false);

    rig.change("garden", |garden| garden.broken.clear());
    let answer = rig.refresh();
    assert_eq!(answer["epochs"][0]["last"]["asked"], tally(1, 1, 2, 2));
    assert_eq!(answer["epochs"][0]["last"]["unread"], 0);
    assert_eq!(answer["again"], false);
}

#[test]
fn only_a_get_for_its_own_address_is_answered_and_never_with_the_token() {
    let rig = Rig::new(vec![("garden", garden()), ("kitchen", kitchen())]);
    rig.change("kitchen", |kitchen| kitchen.refused = true);
    let own = rig.host.as_str();
    let port = own.split_once(':').unwrap().1;
    let mut answers = Vec::new();

    let localhost = format!("localhost:{port}");
    let elsewhere = format!("board.example:{port}");
    for hosts in [
        &[elsewhere.as_str()][..],
        &[localhost.as_str()],
        &["127.0.0.1"],
        &[own, elsewhere.as_str()],
        &[],
    ] {
        for path in ["/", "/board.json"] {
            let answer = rig.send("GET", path, hosts);
            // Without a `Host`, hyper or cm may refuse it first.
            assert!(answer.starts_with("HTTP/1.1 4"), "{hosts:?}: {answer}");
            assert!(!answer.contains("garden"), "{hosts:?}: {answer}");
            answers.push(answer);
        }
    }
    for method in ["POST", "PUT", "DELETE", "OPTIONS", "HEAD"] {
        let answer = rig.send(method, "/board.json", &[own]);
        assert!(answer.starts_with("HTTP/1.1 405"), "{method}: {answer}");
        answers.push(answer);
    }
    // None of those reached the API.
    assert_eq!(rig.api.requests().len(), 0);

    let missing = rig.send("GET", "/read.jwt", &[own]);
    assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    let page = rig.send("GET", "/", &[own]);
    assert!(page.starts_with("HTTP/1.1 200"), "{page}");
    assert!(page.contains("text/html"), "{page}");
    answers.extend([missing, page]);
    answers.push(rig.send("GET", "/board.json", &[own]));
    assert!(answers.last().unwrap().contains("garden"));

    for epoch in ["garden", "kitchen"] {
        let file = rig.tokens.path().join(epoch).join("read.jwt");
        let token = std::fs::read_to_string(file).unwrap();
        let sent = format!("Bearer {token}");
        let requests = rig.api.requests();
        assert!((requests.iter()).any(|r| r.header("authorization") == Some(&sent)));
        for part in token.split('.').chain([token.as_str()]) {
            assert!(answers.iter().all(|answer| !answer.contains(part)));
        }
    }
}

/// Runs the page's own script in Node, with a clock and a document the script can't tell from
/// a browser's. CI has Node; a machine without it skips this.
#[test]
fn the_page_refreshes_while_seen_and_keeps_its_last_answer() {
    let found = Command::new("node").arg("--version").output();
    if found.is_err() && std::env::var_os("CI").is_none() {
        eprintln!("skipped: no node");
        return;
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let out = Command::new("node")
        .arg(root.join("tests/board_web/page.js"))
        .arg(root.join("src/board/page.html"))
        .output()
        .unwrap();
    let (stdout, stderr) = common::text(&out);
    assert!(out.status.success(), "{stdout}{stderr}");
}

#[test]
fn machine_wait_is_read_each_refresh_for_the_gate_and_its_subject() {
    let mut garden = Epoch::new(
        &["build", "ship"],
        vec![
            line("plant", "build", "submitted"),
            on(line("plant~land~1", "ship", "working"), "PLANT"),
        ],
    );
    garden.ship_notes = common::machine_notes().as_array().unwrap().clone();
    let rig = Rig::new(vec![("garden", garden)]);
    let check = |wait: Value| {
        let answer = rig.refresh();
        let work = &answer["epochs"][0]["last"]["lanes"][0]["cards"][0];
        assert_eq!(work["machine_wait"], wait, "{answer}");
        assert_eq!(work["made"][0]["machine_wait"], wait, "{answer}");
    };
    check(json!(common::MACHINE_WAIT));
    rig.change("garden", |g| g.set("plant~land~1", "planned"));
    check(json!(common::MACHINE_WAIT));
    rig.change("garden", |g| {
        g.ship_notes
            .push(json!({"generation":2,"note":"retry used for head: rerun of runs 123, jobs 11"}))
    });
    check(Value::Null);
    assert_eq!(rig.asked_for("/cards/"), 3);
    rig.change("garden", |g| {
        g.ship_notes.pop();
        g.set("plant~land~1", "shipped");
    });
    check(Value::Null);
    check(Value::Null);
    assert_eq!(rig.asked_for("/cards/"), 4);
}
