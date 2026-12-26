//! What the loop tells the API of itself at the end of a pass: where each release stands, and
//! the ship gates that wait for a machine.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

/// Every word the API was sent, each with the run token.
pub(super) fn said(api: &StandIn) -> Vec<Value> {
    let sent = requests(api, LOOP);
    assert!(sent.iter().all(|req| {
        let token = req.header("authorization").unwrap();
        let body = token.split('.').nth(1).unwrap();
        use base64::Engine as _;
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body);
        let claims: Value = serde_json::from_slice(&body.unwrap()).unwrap();
        req.method == "PUT" && claims["scope"].to_string().contains("run")
    }));
    sent.iter().map(Request::json).collect()
}

/// `since` taken out of a release, and checked to be a time.
fn since(release: &mut Value) -> u64 {
    let since = release.as_object_mut().unwrap().remove("since").unwrap();
    assert!(since.as_u64().unwrap() > 1_000_000_000, "{since}");
    since.as_u64().unwrap()
}

/// `n` more whole passes of a loop that runs.
fn more(api: &StandIn, n: usize) {
    let seen = requests(api, DEMAND).len();
    calls(api, DEMAND, seen + n + 1);
}

#[test]
fn a_release_that_waits_is_said_once_and_again_when_it_moves() {
    let (rig, forge, _) = counted(6, &SIX[..4]);
    let api = serve(&rig, vec![]);
    let runner = start(&rig, &api);
    more(&api, 4);
    let mut first = said(&api);
    assert_eq!(first.len(), 1, "no change is not sent: {first:?}");
    let began = since(&mut first[0]["releases"][0]);
    let stands = |cards| {
        let tag = sha(10);
        format!("{cards} of 6 card merges since v0.122.0 (source {tag}); no release yet")
    };
    let word = |cards| {
        json!({"waits": [], "releases": [{"name": "dekopon", "newest": "0.122.0",
            "stands": stands(cards), "needs_somebody": false}]})
    };
    assert_eq!(first[0], word(4));

    let mut nodes = line(&merges(100, &SIX[..5]), &sha(10));
    nodes.extend(line(&[(sha(10), "card/demo/released")], &sha(9)));
    forge.history("", &sha(9), nodes, None);
    calls(&api, LOOP, 2);
    more(&api, 3);
    let mut all = said(&api);
    assert_eq!(all.len(), 2, "{all:?}");
    // It still counts, so it stands there since the loop first saw it.
    assert_eq!(since(&mut all[1]["releases"][0]), began);
    assert_eq!(all[1], word(5));
    runner.stop();
}

#[test]
fn a_release_that_failed_is_said_with_its_words_and_needs_somebody() {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    forge.runs(&[preview_run(801, &source, Some("failure"))]);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 2);
    let said = said(&api);
    let status: Value =
        serde_json::from_str(&fs::read_to_string(rig.path("settings.toml.status.json")).unwrap())
            .unwrap();
    let failed = &status["releases"][0];
    assert_eq!(
        said,
        [
            json!({"waits": [], "releases": [{"name": "dekopon", "newest": "0.122.0",
            "stands": "the preview run 801 ended failure", "since": failed["since"],
            "needs_somebody": true}]})
        ]
    );
}

#[test]
fn an_epoch_with_no_release_says_none() {
    let rig = Rig::new();
    Forge::new(&rig);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 2);
    assert_eq!(said(&api), [json!({"releases": [], "waits": []})]);
}

/// A stand-in whose `/loop` answers by `how`, and every other route as [`serve`]'s.
fn serve_loop(
    rig: &Rig,
    lanes: Vec<Value>,
    how: impl Fn() -> Option<Reply<String>> + Send + 'static,
) -> StandIn {
    let state = rig.basic(lanes);
    let api = StandIn::start_with(move |req, _| match req.path.as_str() {
        "/hook" => Reply::Answer(200, "ok".to_owned()),
        LOOP => how().unwrap_or_else(|| state.answer(req).into()),
        _ => state.answer(req).into(),
    });
    fs::write(rig.path("hook-url"), format!("{}/hook\n", api.url)).unwrap();
    api
}

const NOT_TAKEN: &str = "the API did not take where the releases stand";

#[test]
fn a_refused_or_lost_send_is_one_line_a_pass_and_holds_up_nothing() {
    for lost in [false, true] {
        let rig = Rig::new();
        let (forge, source, commit) = previewed(&rig);
        forge.after().runs(&[
            preview_run(801, &source, Some("success")),
            publish_run(802, &source, None),
        ]);
        let taken = Arc::new(AtomicUsize::new(0));
        let open = taken.clone();
        let build = lane("build", &["card-1"], 1, 0);
        let api = serve_loop(&rig, vec![build], move || {
            let refused = Reply::Answer(404, problem("no_path", "no such route"));
            match (open.load(Ordering::SeqCst), lost) {
                (0, false) => Some(refused),
                (0, true) => Some(Reply::Disconnect),
                _ => None,
            }
        });
        let runner = start(&rig, &api);
        more(&api, 4);
        // The claim and the publish went on, and each pass sent it again.
        calls(&api, "/claims", 1);
        assert_eq!(writes(&rig), vec![publish_dispatch(&source, &commit)]);
        let tried = said(&api);
        assert!(tried.len() >= 3, "{tried:?}");
        taken.store(1, Ordering::SeqCst);
        let refused = requests(&api, LOOP).len();
        calls(&api, LOOP, refused + 1);
        more(&api, 4);
        let all = said(&api);
        // One more can have been under way when the API began to take it.
        assert!(all.len() <= refused + 2, "{all:?}");
        let last = all.last().unwrap()["releases"][0]["stands"].clone();
        assert_eq!(last, "waiting for the publish run 802 of 0.123.0");
        let log = text(&runner.stop()).1;
        let lines = messages(&log).filter(|l| l.contains(NOT_TAKEN)).count();
        assert!(
            (1..=refused).contains(&lines),
            "{lines} of {refused}: {log}"
        );
        let passes = messages(&log).filter(|l| l.starts_with(PASS_LINE)).count();
        assert!(lines <= passes, "{log}");
    }
}

/// The word is due again after a second here, for the ten minutes of a release build.
fn said_again_soon(rig: &Rig, api: &StandIn) -> Runner {
    let mut command = rig.cmd(api);
    command.env("CM_TEST_AGAIN_SECONDS", "1");
    start_by(rig, command)
}

#[test]
fn the_same_word_is_said_again_when_due_through_a_motorcade_and_broken_settings() {
    let (rig, _forge, _) = counted(6, &SIX[..4]);
    let api = serve(&rig, vec![]);
    let runner = said_again_soon(&rig, &api);
    calls(&api, LOOP, 2);
    // A named run holds the epoch: this loop passes no more, and still says it is there.
    let lock = fs::File::open(rig.path("state/cm/demo/passes.lock")).unwrap();
    lock.lock().unwrap();
    let seen = requests(&api, DEMAND).len();
    let heard = said(&api).len();
    calls(&api, LOOP, heard + 2);
    assert_eq!(requests(&api, DEMAND).len(), seen);
    drop(lock);
    more(&api, 1);
    let good = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings("not toml");
    more(&api, 2);
    let heard = said(&api).len();
    calls(&api, LOOP, heard + 2);
    rig.settings(&good);
    let all = said(&api);
    assert!(all.iter().all(|word| *word == all[0]), "{all:?}");
    runner.stop();
}

#[test]
fn a_journal_that_does_not_read_is_what_the_release_stands_at() {
    let (rig, _forge, _) = counted(6, &SIX[..4]);
    let api = serve(&rig, vec![]);
    let runner = start(&rig, &api);
    calls(&api, LOOP, 1);
    let journal = rig.path("state/cm/demo/release.json");
    fs::write(&journal, "{").unwrap();
    calls(&api, LOOP, 2);
    more(&api, 2);
    let all = said(&api);
    assert_eq!(all.len(), 2, "{all:?}");
    let release = &all[1]["releases"][0];
    assert_eq!(release["newest"], "0.122.0");
    assert_eq!(release["needs_somebody"], false);
    let stands = release["stands"].as_str().unwrap();
    assert!(stands.contains("release.json"), "{stands}");
    runner.stop();
}

#[test]
fn a_ship_gate_that_waits_for_a_machine_is_said_until_it_goes_on() {
    let rig = Rig::new();
    Forge::new(&rig);
    let state = rig.basic(vec![lane("build", &[], 1, 0)]);
    // The gate waits, then its read fails, then its last note says it goes on.
    let step = Arc::new(Mutex::new("waits"));
    let now = step.clone();
    let line = |card: &str, lane: &str, state: &str| json!({"card": card, "lane": lane, "state": state, "stale": [], "waits_on": []});
    let api = StandIn::start(move |req, _| {
        if board_read(req) {
            let mut board = board(json!([{"lane": "ship", "paused": false}]));
            board["cards"] = json!([
                line("a", "build", "submitted"),
                line("a~ship~1", "ship", "planned"),
                line("b~ship~1", "ship", "submitted")
            ]);
            return (200, board.to_string());
        }
        if req.path != "/v1/epochs/demo/cards/a~ship~1" {
            return state.answer(req);
        }
        let mut notes = machine_notes();
        match *now.lock().unwrap() {
            "waits" => {}
            "fails" => return (403, problem("wrong_scope", "not with this token")),
            _ => notes
                .as_array_mut()
                .unwrap()
                .push(json!({"generation": 2, "note": "armed"})),
        }
        let mut view: Value = serde_json::from_str(&ship::gate("a~ship~1").1).unwrap();
        view["detail"]["notes"] = notes;
        (200, view.to_string())
    });
    let runner = start(&rig, &api);
    calls(&api, LOOP, 1);
    // Since the first note that asks for this head, as `cm why` says it.
    let waits = json!({"releases": [], "waits": [{"card": "a~ship~1", "since": 60,
        "machine": "GitHub runner for CI result"}]});
    *step.lock().unwrap() = "fails";
    more(&api, 3);
    assert_eq!(said(&api), [waits]);
    *step.lock().unwrap() = "goes on";
    calls(&api, LOOP, 2);
    more(&api, 2);
    assert_eq!(said(&api)[1..], [json!({"releases": [], "waits": []})]);
    let log = text(&runner.stop()).1;
    let why = "cannot read which ship gates wait for a machine: refused wrong_scope";
    assert!(log.contains(why), "{log}");
}
