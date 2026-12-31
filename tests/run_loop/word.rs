//! What the loop tells the API of itself at the end of a pass: where each release stands, and
//! the ship gates that wait for a machine.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

/// Every word the API was sent, each with the run token.
pub(super) fn said(api: &StandIn) -> Vec<Value> {
    let sent = requests(api, LOOP);
    assert!(sent.iter().all(|req| req.method == "PUT" && run_token(req)));
    sent.iter().map(Request::json).collect()
}

/// `since` taken out of a release, and checked to be a time.
fn since(release: &mut Value) -> u64 {
    let since = release.as_object_mut().unwrap().remove("since").unwrap();
    assert!(since.as_u64().unwrap() > 1_000_000_000, "{since}");
    since.as_u64().unwrap()
}

/// Wait for complete rounds even if the worker passes are faster.
pub(super) fn more(api: &StandIn, n: usize) {
    let enough = reports(api).len() + n;
    until(|| (reports(api).len() >= enough).then_some(()));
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
    let (forge, source) = due(&rig);
    forge.runs(&[publish_run(801, &source, Some("failure"))]);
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
            "stands": "the publish run 801 ended failure", "since": failed["since"],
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
        let (forge, source) = due(&rig);
        forge.after().runs(&[publish_run(802, &source, None)]);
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
        assert_eq!(writes(&rig), vec![publish_dispatch(&source)]);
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
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 3);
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
    assert!(reports(&api).len() >= 3);
    assert_eq!(reports(&api).last().unwrap()["rows"][0]["repo"], REPO);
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
    let broke = format!("error downloading: Get \"{SIGNED}\": EOF\n");
    let (rig, forge, head) = counted(6, &SIX);
    forge.ci(&head, &[run(901, "CI", Some("success"), 1)]);
    let error = forge.0.join("floor-901.error");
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

#[test]
fn a_dispatch_refused_is_kept_and_said_without_its_signature() {
    let (rig, forge, _) = counted(6, &SIX);
    let refused = format!("HTTP 403: Forbidden ({SIGNED})\n");
    fs::write(forge.0.join("write-error"), refused).unwrap();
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
    let (forge, source) = due(&rig);
    forge.runs(&[publish_run(801, &source, Some("failure"))]);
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
    let (rig, forge, source) = counted(6, &SIX);
    forge.ci(&source, &[run(801, "CI", Some("success"), 1)]);
    forge.floor(801, "minor");
    forge.after().runs(&[publish_run(802, &source, None)]);
    let sees = r#"printf '%s\n' "${GH_DEBUG-unset}." >> "$HOME/gh-debug""#;
    tool(&rig.path("bin"), "gh", &format!("{sees}\n{GH}"));
    let api = serve(&rig, vec![]);
    let mut command = rig.cmd(&api);
    command.env("GH_DEBUG", "api").env("DEBUG", "api");
    passes_by(&rig, &api, 2, command);
    // Reads, the floor download and the publish's dispatch.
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

fn run_token(req: &Request) -> bool {
    use base64::Engine as _;
    let token = req.header("authorization").unwrap();
    let body = token.split('.').nth(1).unwrap();
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body);
    let claims: Value = serde_json::from_slice(&body.unwrap()).unwrap();
    claims["scopes"] == crate::common::scopes("run") && claims["sub"] == "run"
}

pub(super) fn reports(api: &StandIn) -> Vec<Value> {
    let calls = requests(api, FACTS);
    assert!(calls.iter().all(run_token));
    calls
        .iter()
        .filter(|r| r.method == "PUT")
        .map(Request::json)
        .collect()
}

pub(super) fn answer(
    req: &Request,
    pass: usize,
    wanted: &Value,
    pending: Option<bool>,
) -> Reply<String> {
    let body = if req.method == "GET" {
        let mut body = json!({"lineage":"l-1","at":100+pass,"pass":pass,"wanted":wanted});
        if let Some(request) = pending {
            body["report_pending"] = json!(request);
        }
        body
    } else {
        json!({"lanes":[]})
    };
    Reply::Answer(200, body.to_string())
}

#[test]
fn full_reports_follow_each_pass_through_reopening_loss_and_missing_routes() {
    let rig = Rig::new();
    deploy::each::plugins(&rig, &["wind", "sun", "cm"]);
    let settings = rig.path("settings.toml");
    let open = fs::read_to_string(&settings).unwrap();
    rig.settings(&open.replace("[lanes.build]", "[lanes.build]\nceiling = 0"));
    let state = rig.basic(vec![]);
    let pass = Cell::new(0);
    let api = StandIn::start_with(move |req, _| {
        if req.path != FACTS {
            return state.answer(req).into();
        }
        if req.method == "GET" {
            pass.set(pass.get() + 1);
            if matches!(pass.get(), 4 | 5) {
                return Reply::Answer(404, problem("no_path", "no such route"));
            }
            if pass.get() == 6 {
                let body = json!({"lineage":"l-1","at":106,"pass":6,"wanted":[],"unrelated":true});
                return Reply::Answer(200, body.to_string());
            }
        } else {
            if pass.get() == 2 {
                fs::write(&settings, &open).unwrap();
            }
            if pass.get() == 3 {
                return Reply::Disconnect;
            }
        }
        answer(req, pass.get(), &json!([]), None)
    });
    let runner = start(&rig, &api);
    until(|| (reports(&api).len() >= 4).then_some(()));
    let log = text(&runner.stop()).1;
    assert!(log.contains("unrelated"), "{log}");
    let reports = reports(&api);
    assert!(reports.len() >= 4, "{reports:?} {log}");
    for (report, pass) in reports.iter().zip([1, 2, 3, 7]) {
        let closed = if pass < 3 {
            json!(["build"])
        } else {
            json!([])
        };
        assert_eq!(
            *report,
            json!({"lineage":"l-1","at":100+pass,"pass":pass,
            "rows":[{"name":"cm","repo":"acme/plugin-cm","kinds":["released"]},
                    {"name":"sun","repo":"acme/plugin-sun","kinds":["released"]},
                    {"name":"wind","repo":"acme/plugin-wind","kinds":["released"]}],
            "closed":closed,"readings":[]})
        );
    }
    assert_eq!(
        messages(&log)
            .filter(|l| l.contains("cannot report facts"))
            .count(),
        3,
        "{log}"
    );
    assert_eq!(
        messages(&log)
            .filter(|l| l.contains("no such route") && l.contains("facts"))
            .count(),
        1,
        "{log}"
    );
}

fn fact_api(rig: &Rig, wanted: Value) -> StandIn {
    let state = rig.basic(vec![]);
    let pass = Cell::new(0);
    StandIn::start_with(move |req, _| {
        if req.path == FACTS {
            if req.method == "GET" {
                pass.set(pass.get() + 1);
            }
            return answer(req, pass.get(), &wanted, None);
        }
        state.answer(req).into()
    })
}

pub(super) fn fact(key: &str, kind: &str, row: &str) -> Value {
    json!({"key":key,"kind":kind,"row":row,"repo":REPO,"since":1,"answer":"unknown"})
}

pub(super) fn tag(forge: &Forge, version: &str, id: u32, parent: u32, message: &str) {
    forge.answer(
        &format!("repos/{REPO}/commits/refs/tags/v{version}"),
        json!({"sha":sha(id),"parents":[{"sha":sha(parent)}],"commit":{"message":message}}),
    );
}

pub(super) fn comparison_path(repo: &str, target: u32, head: u32) -> String {
    format!(
        "repos/{repo}/compare/{}...{}?per_page=100&page=1",
        sha(target),
        sha(head)
    )
}

pub(super) fn compare(forge: &Forge, repo: &str, target: u32, head: u32, changes: &[(u32, &str)]) {
    let commits: Vec<_> = changes
        .iter()
        .map(|(id, msg)| json!({"sha":sha(*id),"commit":{"message":msg}}))
        .collect();
    let status = if changes.is_empty() {
        "behind"
    } else {
        "ahead"
    };
    forge.answer(
        &comparison_path(repo, target, head),
        json!({"status":status, "total_commits":commits.len(), "commits":commits}),
    );
}

pub(super) fn cm_repo() -> &'static str {
    env!("CARGO_PKG_REPOSITORY")
        .strip_prefix("https://github.com/")
        .unwrap()
}

fn loop_release() -> (Rig, Forge) {
    let (rig, forge, _) = counted(6, &SIX[..4]);
    let repo = cm_repo();
    rig.settings(
        &fs::read_to_string(rig.path("settings.toml"))
            .unwrap()
            .replace("[release.dekopon]", "[release.runner]")
            .replace(REPO, repo)
            .replace("tag_prefix = \"v\"", "tag_prefix = \"cm-\"")
            .replace("chart_tag_prefix = \"chart-\"", ""),
    );
    forge.answer(&runs_path(repo), json!({"workflow_runs":[]}));
    forge.answer(
        &format!("repos/{repo}/git/matching-refs/tags/cm-"),
        json!([[{"ref":"refs/tags/cm-0.122.0","object":{"sha":sha(10),"type":"commit"}}]]),
    );
    forge.history_for(
        repo,
        "",
        &sha(9),
        line(&merges(100, &SIX[..4]), &sha(10)),
        None,
    );
    (rig, forge)
}

fn loop_fact(key: &str, kind: &str) -> Value {
    let mut f = fact(key, kind, "runner");
    f["repo"] = json!(cm_repo());
    f
}

pub(super) fn publication_path(repo: &str) -> String {
    format!("publications-{}", repo.replace('/', "-"))
}

pub(super) fn publications(forge: &Forge, repo: &str, nodes: Value) {
    forge.answer(
        &publication_path(repo),
        json!({"data":{"repository":{"releases":{
            "nodes":nodes, "pageInfo":{"hasNextPage":false}
        }}}}),
    );
}

#[test]
fn release_readings_and_blockers_ignore_row_case() {
    let (rig, forge) = loop_release();
    let repo = cm_repo();
    publications(
        &forge,
        repo,
        json!([{"tagName":"cm-0.122.0","isDraft":false}]),
    );
    let state = rig.basic(vec![]);
    let pass = Cell::new(0);
    let api = StandIn::start_with(move |req, _| {
        if req.path != FACTS {
            return state.answer(req).into();
        }
        if req.method == "GET" {
            pass.set(pass.get() + 1);
        }
        let version = |key, kind, row: &str, target: &str| {
            let mut f = loop_fact(key, kind);
            f["row"] = json!(row);
            f["version"] = json!(target);
            f
        };
        let (live, published) = if pass.get() == 1 {
            ("Runner", "RUNNER")
        } else {
            ("runner", "runner")
        };
        let mut shared = version("Shared", "live", live, "0.122.0");
        shared["wanted_by"] = json!(["first", "second"]);
        let mut released = version("Published", "released", published, "0.122.0");
        released["repo"] = json!(repo.to_ascii_uppercase());
        let mut other = version("Other", "live", live, "0.122.0");
        other["repo"] = json!(REPO);
        let wanted = json!([
            shared,
            released,
            version("NextLive", "live", live, "0.123.0"),
            version("NextRelease", "released", published, "0.123.0"),
            other,
            version("Absent", "live", "Missing", "0.122.0")
        ]);
        answer(req, pass.get(), &wanted, None)
    });
    let mut cmd = rig.cmd(&api);
    cmd.env("CM_RUN_VERSION", "0.122.0");
    let log = passes_by(&rig, &api, 2, cmd);
    let reports = reports(&api);
    assert!(reports.len() >= 2, "{log}");
    let words = said(&api);
    let blocker = words[0]["releases"][0]["stands"].as_str().unwrap();
    assert!(blocker.contains("4 of 6"), "{blocker}");
    for (report, (pass, row)) in reports.iter().zip([(1, "Runner"), (2, "runner")]) {
        assert_eq!(report["pass"], pass);
        assert_eq!(
            report["rows"],
            json!([{"name":"runner","repo":repo,"kinds":["released","live"]}])
        );
        let readings = report["readings"].as_array().unwrap();
        assert_eq!(readings.len(), 6, "{report}");
        let reading = |key: &str| readings.iter().find(|r| r["key"] == key).unwrap();
        for key in ["Shared", "Published"] {
            let r = reading(key);
            assert_eq!(r["answer"], "yes", "{r}");
            assert_eq!(r["seen"], "0.122.0");
            assert_eq!(r["reason"], "found 0.122.0");
        }
        for key in ["NextLive", "NextRelease"] {
            let r = reading(key);
            assert_eq!(r["answer"], "no", "{r}");
            assert_eq!(r["seen"], "0.122.0");
            assert_eq!(
                r["reason"],
                format!("waiting for 0.123.0, saw 0.122.0. {blocker}")
            );
        }
        let other = reading("Other");
        assert_eq!(other["answer"], "unknown", "{other}");
        assert!(
            other["reason"]
                .as_str()
                .unwrap()
                .starts_with(&format!("no release {row} for {REPO}"))
        );
        let absent = reading("Absent");
        assert_eq!(absent["answer"], "unknown", "{absent}");
        assert_eq!(absent["reason"], format!("no release Missing for {repo}"));
    }
}

#[test]
fn publication_and_the_running_loop_are_separate_readings() {
    let (rig, forge) = loop_release();
    let repo = cm_repo();
    let mut published = loop_fact("publication", "released");
    published["version"] = json!("0.122.0");
    let mut live = loop_fact("running", "live");
    live["version"] = json!("0.122.0");
    let mut later = loop_fact("later", "live");
    later["card"] = json!("next");
    later["commit"] = json!(sha(101));
    let mut missing = loop_fact("missing", "live");
    missing["card"] = json!("library");
    let mut gone = loop_fact("gone", "live");
    gone["card"] = json!("lost");
    gone["commit"] = json!(sha(404));
    let api = fact_api(&rig, json!([published, live, later, missing, gone]));
    let path = publication_path(repo);
    publications(
        &forge,
        repo,
        json!([{"tagName":"cm-0.122.0","isDraft":true}]),
    );
    forge.slow(&path, 1);
    for (version, id) in [("0.121.0", 1), ("0.122.0", 10)] {
        forge.answer(
            &format!("repos/{repo}/commits/refs/tags/cm-{version}"),
            json!({"sha":sha(id),"parents":[{"sha":sha(id-1)}],
                   "commit":{"message":format!("Release cm {version}\n\n{} with its version.",sha(id-1))}}),
        );
        compare(&forge, repo, 101, id, &[]);
    }
    let read = |version: &str| {
        let mut cmd = rig.cmd(&api);
        cmd.env("CM_RUN_VERSION", version);
        let before = reports(&api).len();
        let log = passes_by(&rig, &api, 1, cmd);
        let all = reports(&api);
        assert!(all.len() > before, "{log}");
        let report = &all[before];
        assert_eq!(
            report["rows"],
            json!([{"name":"runner","repo":repo,"kinds":["released","live"]}])
        );
        report["readings"].clone()
    };
    let draft = read("0.121.0");
    assert_eq!(draft[0]["answer"], "no", "{draft}");
    assert_eq!(draft[0]["offset"], 0);
    assert!(draft[1]["offset"].as_u64().unwrap() >= 1);
    forge.slow(&path, 0);
    publications(
        &forge,
        repo,
        json!([{"tagName":"cm-0.122.0","isDraft":false}]),
    );
    let old = read("0.121.0");
    assert_eq!(old[0]["answer"], "yes", "{old}");
    assert_eq!(old[1]["answer"], "no", "{old}");
    assert_eq!(old[1]["seen"], "0.121.0");
    let current = read("0.122.0");
    assert_eq!(current[1]["answer"], "yes");
    assert_eq!(current[1]["seen"], "0.122.0");
    assert_eq!(current[2]["answer"], "no");
    assert!(
        current[2]["reason"].as_str().unwrap().contains("4 of 6"),
        "{current}"
    );
    assert_eq!(current[3]["answer"], "unknown");
    assert!(current[3]["reason"].as_str().unwrap().contains("library"));
    assert_eq!(current[4]["answer"], "unknown");
    let reason = current[4]["reason"].as_str().unwrap();
    assert!(
        reason.contains("lost") && reason.contains("404"),
        "{reason}"
    );
}

pub(super) fn wanted_release(forge: &Forge) {
    forge.answer(
        &format!("repos/{REPO}/commits/refs/tags/v0.122.0"),
        json!({"sha":sha(29),"parents":[{"sha":sha(10)}],
        "commit":{"message":format!("Release v0.122.0 (chart 1.4.0)\n\nSource: {}", sha(10))},
        "files":[
            {"filename":"Cargo.toml","status":"modified","additions":1,"deletions":1,
             "patch":"@@ -2 +2 @@\n-version = \"0.121.0\"\n+version = \"0.122.0\""},
            {"filename":"openapi.yaml","status":"modified","additions":1,"deletions":1,
             "patch":"@@ -3 +3 @@\n-  version: 0.121.0\n+  version: 0.122.0"}
        ]}),
    );
    tag(
        forge,
        "0.123.0",
        30,
        20,
        &format!("Release v0.123.0\n\nSource: {}", sha(20)),
    );
    compare(forge, REPO, 29, 30, &[]);
    compare(
        forge,
        REPO,
        10,
        30,
        &[(20, "more"), (30, "Release v0.123.0")],
    );
}

#[test]
fn sibling_version_commits_and_reverts_through_the_tag() {
    let (rig, forge, _) = counted(6, &SIX[..4]);
    let mut version = fact("version", "released", "dekopon");
    version["version"] = json!("0.122.0");
    let mut merge = fact("merge", "released", "dekopon");
    merge["commit"] = json!(sha(10));
    let api = fact_api(&rig, json!([version, merge]));
    wanted_release(&forge);
    let read = |version: &str, head, changes: &[(u32, &str)], expected: &str| {
        let parent = changes[changes.len() - 2].0;
        tag(&forge, version, head, parent, changes.last().unwrap().1);
        publications(
            &forge,
            REPO,
            json!([{"tagName":format!("v{version}"),"isDraft":false}]),
        );
        compare(&forge, REPO, 10, head, changes);
        let before = reports(&api).len();
        passes(&rig, &api, 1);
        let all = reports(&api);
        let readings = all[before]["readings"].as_array().unwrap();
        assert_eq!(readings.len(), 2);
        for reading in readings {
            assert_eq!(reading["answer"], expected, "{reading}");
            if expected == "no" {
                assert!(reading["reason"].as_str().unwrap().contains(&sha(31)));
            }
        }
    };
    let revert = format!("Revert change\n\nThis reverts commit {}.", sha(10));
    let restore = format!("Restore change\n\nThis reverts commit {}.", sha(31));
    read("0.123.0", 30, &[(20, "more"), (30, "version")], "yes");
    read("0.124.0", 31, &[(20, "more"), (31, &revert)], "no");
    read(
        "0.125.0",
        32,
        &[(20, "more"), (31, &revert), (32, &restore)],
        "yes",
    );
}

#[test]
fn stopping_during_either_facts_call_leaves_the_next_pass_to_start_fresh() {
    for nth in [1, 2] {
        let rig = Rig::new();
        let api = fact_api(&rig, json!([]));
        let held = api.hold(nth, |req| req.path == FACTS);
        let runner = start(&rig, &api);
        calls(&api, FACTS, nth);
        runner.stop();
        assert_eq!(requests(&api, FACTS).len(), nth);
        drop(held);
        passes(&rig, &api, 1);
        assert_eq!(requests(&api, FACTS)[nth].method, "GET");
        assert_eq!(reports(&api).last().unwrap()["rows"], json!([]));
    }
}

#[test]
fn a_future_version_without_a_tag_is_unmet_for_both_kinds() {
    let (rig, forge) = loop_release();
    let repo = cm_repo();
    let mut published = loop_fact("publication", "released");
    let mut live = loop_fact("running", "live");
    published["version"] = json!("0.123.0");
    live["version"] = json!("0.123.0");
    publications(
        &forge,
        repo,
        json!([{"tagName":"cm-0.122.0","isDraft":false}]),
    );
    let api = fact_api(&rig, json!([published, live]));
    let mut cmd = rig.cmd(&api);
    cmd.env("CM_RUN_VERSION", "0.122.0");
    passes_by(&rig, &api, 1, cmd);
    let readings = &reports(&api)[0]["readings"];
    for i in 0..2 {
        assert_eq!(readings[i]["answer"], "no", "{readings}");
        assert_eq!(readings[i]["seen"], "0.122.0");
        assert!(readings[i]["reason"].as_str().unwrap().contains("0.123.0"));
    }
    assert!(
        !fs::read_to_string(rig.path("home/gh-calls"))
            .unwrap()
            .contains("refs/tags/cm-0.123.0")
    );
}

pub(super) fn wanted_hotfix(forge: &Forge) {
    tag(
        forge,
        "0.122.0",
        29,
        10,
        &format!("Revert change\n\nThis reverts commit {}.", sha(10)),
    );
    tag(forge, "0.123.0", 10, 9, "main");
    compare(forge, REPO, 29, 10, &[]);
}

#[test]
fn a_wanted_hotfix_is_not_its_parent() {
    let (rig, forge, _) = counted(6, &SIX[..4]);
    let mut version = fact("version", "released", "dekopon");
    version["version"] = json!("0.122.0");
    let api = fact_api(&rig, json!([version]));
    wanted_hotfix(&forge);
    let newest = json!({"tagName":"v0.123.0","isDraft":false});
    publications(&forge, REPO, json!([newest]));
    passes(&rig, &api, 1);
    let first = &reports(&api)[0]["readings"][0];
    assert_eq!(first["answer"], "no", "{first}");
    for message in [
        format!("Release v0.122.01\n\nSource: {}", sha(10)),
        format!("Release v0.122.0\n\nSource: {}", sha(9)),
        format!("Release v0.122.0\n\nThis reverts commit {}.", sha(10)),
    ] {
        tag(&forge, "0.122.0", 29, 10, &message);
        passes(&rig, &api, 1);
        let all = reports(&api);
        let reading = &all.last().unwrap()["readings"][0];
        assert_eq!(reading["answer"], "no", "{message}: {reading}");
    }
    wanted_hotfix(&forge);
    publications(
        &forge,
        REPO,
        json!([newest, {"tagName":"v0.122.0","isDraft":false}]),
    );
    passes(&rig, &api, 1);
    let reports = reports(&api);
    let published = &reports.last().unwrap()["readings"][0];
    assert_eq!(published["answer"], "yes", "{published}");
    assert_eq!(published["seen"], "0.122.0");
}

#[test]
fn a_registry_publication_needs_no_github_release() {
    let (rig, forge, _) = counted(6, &SIX[..4]);
    publications(&forge, REPO, json!([]));
    let registry = StandIn::start(|req, n| {
        assert_eq!(req.path, "/v2/acme/app/tags/list");
        assert_eq!(req.method, "GET");
        assert_eq!(req.header("authorization"), None);
        match n {
            0 => (
                200,
                json!({"name":"acme/app", "tags":["v0.121.0"]}).to_string(),
            ),
            1 => (
                200,
                json!({"name":"acme/app", "tags":["latest","v0.122.0"]}).to_string(),
            ),
            _ => (503, "offline".into()),
        }
    });
    configure_with(
        &rig,
        6,
        &format!("registry = \"{}/v2/acme/app\"", registry.url),
    );
    let mut version = fact("version", "released", "dekopon");
    version["version"] = json!("0.122.0");
    let api = fact_api(&rig, json!([version]));
    passes(&rig, &api, 3);
    let reports = reports(&api);
    for (report, answer) in reports.iter().zip(["no", "yes", "unknown"]) {
        assert_eq!(report["readings"][0]["answer"], answer, "{report}");
    }
    assert_eq!(reports[1]["readings"][0]["seen"], "0.122.0");
    assert!(
        reports[2]["readings"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("503")
    );
}

#[test]
fn worker_exits_add_no_github_reads_during_a_held_facts_report() {
    let (rig, forge) = loop_release();
    drain::hold_workers(&rig);
    let state = rig.basic(vec![lane("build", &["first", "second"], 2, 0)]);
    let wanted = ["one", "two"].map(|key| {
        let mut fact = loop_fact(key, "released");
        fact["version"] = json!("0.122.0");
        fact
    });
    let wanted = json!(wanted);
    let api = StandIn::start_with(move |req, _| {
        if req.path == FACTS {
            return answer(req, 1, &wanted, None);
        }
        state.answer(req).into()
    });
    publications(&forge, cm_repo(), json!([]));
    let held = forge.hold(&publication_path(cm_repo()));
    let runner = rig.run(&api, "60");
    held.entered();
    let began = Instant::now();
    calls(&api, "/claims", 2);
    let reads = || fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    let before = reads();
    assert_eq!(before.matches("query ReleaseTips").count(), 1);
    assert_eq!(before.matches("query ReleaseFacts").count(), 1);
    assert_eq!(before.lines().count(), 5, "{before}");

    // Cross the ten-second floor, well before the scheduled minute.
    drain::let_go(&rig);
    calls(&api, "/asks", 2);
    thread::sleep(Duration::from_secs(15).saturating_sub(began.elapsed()));
    assert_eq!(reads(), before);
    assert_eq!(requests(&api, FACTS).len(), 1);
    let passes = requests(&api, DEMAND).len();
    held.release();
    calls(&api, FACTS, 2);
    runner.stop();
    assert_eq!(reads(), before);
    assert_eq!(reports(&api)[0]["readings"].as_array().unwrap().len(), 2);
    assert_eq!(passes, 2);
}

#[test]
fn a_parked_pull_does_not_make_workers_wait_for_publications() {
    let (rig, forge) = loop_release();
    let mut parked = lane("ship", &[], 1, 0);
    parked["outside"] = json!({"waiting":[{"met":false,"pull":"https://github.com/o/r/pull/7"}]});
    let state = rig.basic(vec![lane("build", &["card-1"], 1, 0), parked.clone()]);
    let mut published = loop_fact("publication", "released");
    published["version"] = json!("0.122.0");
    let gate = rig.path("open");
    let api = StandIn::start_with(move |req, _| match req.path.as_str() {
        DEMAND if !gate.exists() => Reply::Answer(200, json!({"lanes":[parked]}).to_string()),
        FACTS => answer(req, 1, &json!([published]), None),
        _ => state.answer(req).into(),
    });
    publications(&forge, cm_repo(), json!([]));
    let held = forge.hold(&publication_path(cm_repo()));
    let runner = rig.run(&api, "10");
    held.entered();
    let began = Instant::now();
    thread::sleep(Duration::from_secs(5));
    fs::write(rig.path("open"), "").unwrap();
    calls(&api, "/claims", 1);
    assert_eq!(requests(&api, DEMAND).len(), 2);
    thread::sleep(Duration::from_secs(40).saturating_sub(began.elapsed()));
    assert!(requests(&api, DEMAND).len() >= 4);
    assert_eq!(requests(&api, FACTS).len(), 1);
    held.release();
    calls(&api, FACTS, 2);
    runner.stop();
}

#[test]
fn a_broken_journal_still_reports_facts_in_the_background() {
    let (rig, forge) = loop_release();
    create(&rig.path("state/cm/demo/release.json"));
    let mut published = loop_fact("publication", "released");
    published["version"] = json!("0.122.0");
    let api = fact_api(&rig, json!([published]));
    publications(&forge, cm_repo(), json!([]));
    let held = forge.hold(&publication_path(cm_repo()));
    let runner = start(&rig, &api);
    held.entered();
    calls(&api, DEMAND, 4);
    assert_eq!(requests(&api, FACTS).len(), 1);
    held.release();
    calls(&api, FACTS, 2);
    runner.stop();
    assert_eq!(reports(&api)[0]["rows"][0]["repo"], cm_repo());
}

#[test]
fn a_slow_forge_can_be_stopped_or_time_out_without_losing_other_readings() {
    let (rig, forge) = loop_release();
    let mut live = loop_fact("running", "live");
    live["version"] = json!("0.122.0");
    let mut published = loop_fact("publication", "released");
    published["version"] = json!("0.122.0");
    let mut later = published.clone();
    later["key"] = json!("later");
    later["version"] = json!("0.123.0");
    let api = fact_api(&rig, json!([live, published, later]));
    publications(
        &forge,
        cm_repo(),
        json!([{"tagName":"cm-0.122.0","isDraft":false}]),
    );
    let held = forge.hold(&publication_path(cm_repo()));
    let runner = start(&rig, &api);
    held.entered();
    calls(&api, DEMAND, requests(&api, DEMAND).len() + 3);
    assert_eq!(requests(&api, FACTS).len(), 1);
    let reads = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert_eq!(reads.matches("query ReleaseFacts").count(), 1);
    assert_eq!(reads.matches("query ReleaseTips").count(), 1);
    runner.stop();
    assert!(reports(&api).is_empty());

    let mut cmd = rig.cmd(&api);
    cmd.env("CM_RUN_VERSION", "0.122.0")
        .env("CM_TEST_FACTS_MS", "500");
    let runner = rig.run_with(cmd, "60");
    calls(&api, FACTS, 3);
    runner.stop();
    held.release();
    let report = &reports(&api)[0];
    assert_eq!(report["closed"], json!([]));
    let samples = &report["readings"];
    assert_eq!(samples[0]["answer"], "yes", "{samples}");
    assert_eq!(samples[1]["answer"], "unknown");
    assert!(samples[1]["reason"].as_str().unwrap().contains("timed out"));
    assert_eq!(samples[2]["answer"], "unknown");
    passes(&rig, &api, 1);
    assert_eq!(reports(&api)[1]["readings"][1]["answer"], "yes");
}

#[test]
fn rows_in_one_repository_share_the_publication_pages() {
    let (rig, forge, _) = counted(6, &SIX[..4]);
    pair(&rig, REPO, None);
    pair_tags(&forge, REPO, "0.1.2", "0.4.2", &sha(10));
    let mut first = fact("one", "released", "cm");
    first["version"] = json!("0.1.2");
    let mut second = fact("two", "released", "cm-ci");
    second["version"] = json!("0.4.2");
    let api = fact_api(&rig, json!([first, second]));
    let path = publication_path(REPO);
    for (page, tag, more) in [("", "cm-0.1.2", true), ("-second", "cm-ci-0.4.2", false)] {
        forge.answer(
            &format!("{path}{page}"),
            json!({"data":{"repository":{"releases":{
                "nodes":[{"tagName":tag,"isDraft":false}],
                "pageInfo":{"hasNextPage":more, "endCursor":"second"}
            }}}}),
        );
    }
    let runner = rig.run(&api, "60");
    calls(&api, FACTS, 2);
    runner.stop();
    let report = &reports(&api)[0];
    for i in 0..2 {
        assert_eq!(report["rows"][i]["kinds"], json!(["released"]));
        assert_eq!(report["readings"][i]["answer"], "yes", "{report}");
    }
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert_eq!(calls.matches("query ReleaseFacts").count(), 2);
}

#[test]
fn only_a_request_for_pending_cards_checks_the_running_loop() {
    let (rig, forge) = loop_release();
    let repo = cm_repo();
    let tag = format!("repos/{repo}/commits/refs/tags/cm-0.122.0");
    forge.answer(
        &tag,
        json!({"sha":sha(10),"parents":[{"sha":sha(9)}],
        "commit":{"message":"On main"}}),
    );
    let state = rig.basic(vec![]);
    let pass = Cell::new(0);
    let api = StandIn::start_with(move |req, _| {
        if req.path != FACTS {
            return state.answer(req).into();
        }
        if req.method == "GET" {
            pass.set(pass.get() + 1);
        }
        let pending = match pass.get() {
            2 => Some(false),
            3 => Some(true),
            _ => None,
        };
        answer(req, pass.get(), &json!([]), pending)
    });
    let mut cmd = rig.cmd(&api);
    cmd.env("CM_RUN_VERSION", "0.122.0");
    let log = passes_by(&rig, &api, 4, cmd);
    let reports = reports(&api);
    assert!(reports.len() >= 4, "{log}");
    for (i, report) in reports.iter().enumerate() {
        let mut row = json!({"name":"runner","repo":repo,"kinds":["released","live"]});
        if i == 2 {
            row["pending_cards"] = json!(["c", "d", "e", "f"]);
        }
        assert_eq!(report["rows"], json!([row]), "{log}");
    }
    let calls = fs::read_to_string(rig.path("home/gh-calls")).unwrap();
    assert_eq!(calls.matches(&tag).count(), 1, "{calls}");
}
