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
        req.method == "PUT"
            && claims["scopes"] == crate::common::scopes("run")
            && claims["sub"] == "run"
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

/// What the loop says, keeps and logs of a download whose signed address `gh` printed.
fn nothing_signed(rig: &Rig, api: &StandIn, log: &str) -> String {
    let words = said(api).pop().unwrap()["releases"][0]["stands"].clone();
    let words = words.as_str().unwrap().to_owned();
    assert!(
        words.contains("https://files.example.test/a.zip"),
        "{words}"
    );
    // The journal is there once a release has begun.
    let journal = fs::read_to_string(rig.path("state/cm/demo/release.json"));
    let journal = journal.unwrap_or_default();
    let status = fs::read_to_string(rig.path("settings.toml.status.json")).unwrap();
    for text in [&*journal, &*status, log, &*words] {
        assert!(!text.contains("made-up"), "{text}");
    }
    let sent = api.requests();
    assert!(
        sent.iter()
            .all(|req| !String::from_utf8_lossy(&req.body).contains("made-up"))
    );
    words
}

const SIGNED: &str = "https://files.example.test/a.zip?se=1&sig=made-up";

#[test]
fn a_download_that_broke_off_is_said_without_its_signature_at_once_and_once_stalled() {
    for floor in [false, true] {
        let broke = format!("error downloading: Get \"{SIGNED}\": EOF\n");
        let (rig, error) = if floor {
            let (rig, forge, head) = counted(6, &SIX);
            forge.ci(&head, &[run(901, "CI", Some("success"), 1)]);
            (rig, forge.0.join("floor-901.error"))
        } else {
            let rig = Rig::new();
            let (forge, _, _) = previewed(&rig);
            (rig, forge.0.join("preview.error"))
        };
        fs::write(error, broke).unwrap();
        let api = serve(&rig, vec![]);
        let log = passes(&rig, &api, 2);
        let words = nothing_signed(&rig, &api, &log);
        assert!(words.contains("EOF"), "{words}");
        stuck::two_hours_on(&rig, 0, "error");
        let log = passes(&rig, &api, 2);
        assert_eq!(nothing_signed(&rig, &api, &log), words);
        let last = said(&api).pop().unwrap();
        assert_eq!(last["releases"][0]["needs_somebody"], true);
    }
}

#[test]
fn a_download_refused_is_kept_and_said_without_its_signature() {
    let rig = Rig::new();
    let (forge, _, _) = previewed(&rig);
    let refused = format!("HTTP 403: Forbidden ({SIGNED})\n");
    fs::write(forge.0.join("preview.error"), refused).unwrap();
    let api = serve(&rig, vec![]);
    let log = passes(&rig, &api, 2);
    let words = nothing_signed(&rig, &api, &log);
    assert!(words.contains("HTTP 403"), "{words}");
    // A journal that an older cm wrote still has it.
    let journal = rig.path("state/cm/demo/release.json");
    let kept = fs::read_to_string(&journal).unwrap();
    let old = kept.replace("https://files.example.test/a.zip", SIGNED);
    assert_ne!(old, kept);
    fs::write(&journal, old).unwrap();
    let heard = said(&api).len();
    passes(&rig, &api, 2);
    let all = said(&api);
    assert!(all.len() > heard);
    assert_eq!(all.last().unwrap()["releases"][0]["stands"], words);
}

/// What `gh` with `GH_DEBUG` set printed of a download, as an older cm kept it.
const ASKED: &str = "> GET /a.zip?se=1&sig=made-up HTTP/1.1\n> Host: files.example.test";

/// A failed release whose `why` and `untold` in the journal hold `saved` is sent with `shown`
/// there after a restart.
fn a_saved_failure_is_sent_as(saved: &str, shown: &str) {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    forge.runs(&[preview_run(801, &source, Some("failure"))]);
    let api = serve(&rig, vec![]);
    passes(&rig, &api, 1);
    let journal = rig.path("state/cm/demo/release.json");
    let mut kept: Value = serde_json::from_str(&fs::read_to_string(&journal).unwrap()).unwrap();
    let ended = &mut kept["releases"]["dekopon"]["ended"][0];
    assert_eq!(ended["ending"], "failed");
    ended["why"] = json!(format!("not downloaded: {saved}"));
    ended["untold"] = json!(format!("the release failed: {saved}"));
    fs::write(&journal, kept.to_string()).unwrap();
    let (words, lines) = (said(&api).len(), told(&api).len());

    passes(&rig, &api, 2);
    let words = said(&api).split_off(words);
    assert_eq!(words.len(), 1, "{words:?}");
    let one_line = format!("not downloaded: {}", shown.replace('\n', " "));
    let line = format!("the release failed: {shown}");
    // Both at once, so a failure shows which of the two was sent the signature.
    assert_eq!(
        (
            &words[0]["releases"][0]["stands"],
            told(&api).split_off(lines)
        ),
        (&json!(one_line), vec![line])
    );
    let sent = api.requests();
    assert!(
        sent.iter()
            .all(|req| !String::from_utf8_lossy(&req.body).contains("made-up"))
    );
}

#[test]
fn a_request_an_older_cm_saved_is_sent_without_its_signature_after_a_restart() {
    a_saved_failure_is_sent_as(ASKED, "> GET /a.zip HTTP/1.1\n> Host: files.example.test");
}

#[test]
fn an_address_an_older_cm_saved_is_sent_without_its_signature_after_a_restart() {
    a_saved_failure_is_sent_as(SIGNED, "https://files.example.test/a.zip");
}

#[test]
fn every_gh_the_loop_starts_is_told_to_print_no_requests() {
    let rig = Rig::new();
    let (forge, source, _) = previewed(&rig);
    forge.after().runs(&[
        preview_run(801, &source, Some("success")),
        publish_run(802, &source, None),
    ]);
    let sees = r#"printf '%s\n' "${GH_DEBUG-unset}." >> "$HOME/gh-debug""#;
    tool(&rig.path("bin"), "gh", &format!("{sees}\n{GH}"));
    let api = serve(&rig, vec![]);
    let mut command = rig.cmd(&api);
    command.env("GH_DEBUG", "api").env("DEBUG", "api");
    passes_by(&rig, &api, 2, command);
    // Reads, the preview's download and the publish's dispatch.
    assert_eq!(writes(&rig).len(), 1);
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert!(calls.contains("run download 801"), "{calls}");
    let seen = fs::read_to_string(rig.path("home/gh-debug")).unwrap();
    assert!(seen.lines().all(|debug| debug == "."), "{seen}");
}

#[test]
fn a_word_whose_answer_was_lost_is_replaced_though_all_is_as_it_was_before() {
    let (rig, forge, _) = counted(6, &SIX[..4]);
    let merged = move |cards: usize| {
        let mut nodes = line(&merges(100, &SIX[..cards]), &sha(10));
        nodes.extend(line(&[(sha(10), "card/demo/released")], &sha(9)));
        forge.history("", &sha(9), nodes, None);
    };
    // A fifth card lands once the first word is taken. The API takes that word too, its answer
    // is lost, and the card is gone again by the next pass.
    let heard = AtomicUsize::new(0);
    let api = serve_loop(&rig, vec![], move || {
        match heard.fetch_add(1, Ordering::SeqCst) {
            0 => merged(5),
            1 => {
                merged(4);
                return Some(Reply::Disconnect);
            }
            _ => {}
        }
        None
    });
    let runner = start(&rig, &api);
    calls(&api, LOOP, 3);
    more(&api, 2);
    let all = said(&api);
    assert_eq!(all.len(), 3, "{all:?}");
    assert_ne!(all[1], all[0]);
    assert_eq!(all[2], all[0]);
    runner.stop();
}
