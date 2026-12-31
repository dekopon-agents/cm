//! SIGTERM: the loop starts nothing new, sees what it started through, then exits.

use super::*;
use named::{card, health, live};

const DRAINING: &str = "cm run: draining: ";
const DRAINED: &str = "cm run: drained: nothing this loop started is still running";

impl Runner {
    /// To the loop alone, as `kill <pid>`.
    pub(super) fn signal(&self, name: &str) {
        let pid = self.0.as_ref().unwrap().id().to_string();
        let sent = Command::new("kill").args(["-s", name, &pid]).status();
        assert!(sent.unwrap().success());
    }

    pub(super) fn running(&mut self) -> bool {
        self.0.as_mut().unwrap().try_wait().unwrap().is_none()
    }
}

/// Waits for the worker of the first claim to be inside its harness, held there.
pub(super) fn held(rig: &Rig, api: &StandIn) -> String {
    let claim = calls(api, "/claims", 1)[0].json();
    let launch = claim["launch"].as_str().unwrap().to_owned();
    let ready = rig.path(&format!("trees.noindex/build/{launch}/worker-ready"));
    until(|| ready.exists().then_some(()));
    launch
}

pub(super) fn hold_workers(rig: &Rig) {
    fs::write(rig.path("home/hold-worker"), "").unwrap();
}

pub(super) fn let_go(rig: &Rig) {
    fs::write(rig.path("home/let-worker-finish"), "").unwrap();
}

/// Whole passes that began after this call.
pub(super) fn more_passes(api: &StandIn, n: usize) {
    let seen = requests(api, DEMAND).len();
    // The first read opens a pass. Give each following read its own wait.
    for advance in 1..=n + 1 {
        calls(api, DEMAND, seen + advance);
    }
}

/// SIGTERM, and passes that began once the loop had read it.
pub(super) fn drain(runner: &Runner, api: &StandIn) {
    runner.signal("TERM");
    more_passes(api, 2);
}

/// `card` is claimable once the file is there, and until then what `first` offers.
fn offering(rig: &Rig, first: &[&str], card: &'static str) -> (StandIn, PathBuf) {
    let state = rig.basic(vec![lane("build", first, 1, 0)]);
    let offer = rig.path("home/offer");
    let file = offer.clone();
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && file.exists() {
            let row = lane("build", &[card], 1, 0);
            return (200, json!({"lanes": [row]}).to_string());
        }
        state.answer(req)
    });
    (api, offer)
}

fn quick(rig: &Rig, api: &StandIn) -> Command {
    let mut command = rig.cmd(api);
    command.env("CM_TEST_EVERY_MS", "100");
    command
}

fn once(log: &str, line: &str) {
    assert_eq!(log.matches(line).count(), 1, "{line}: {log}");
}

#[test]
fn a_drain_starts_nothing_and_keeps_passing_until_the_worker_ends() {
    let rig = Rig::new();
    hold_workers(&rig);
    let (api, offer) = offering(&rig, &["first"], "next");
    let mut runner = rig.run_with(quick(&rig, &api), "1");
    held(&rig, &api);
    drain(&runner, &api);
    fs::write(offer, "").unwrap();
    // A token due within six hours is renewed, so the worker's report still has one.
    let key = rig.key.to_str().unwrap();
    let mint = [
        "--epoch",
        "demo",
        "token",
        "mint",
        "--key",
        key,
        "--template",
        "builder",
        "--lane",
        "build",
        "--sub",
        "night",
        "--for",
        "330m",
    ];
    let out = cm("http://127.0.0.1:1", &rig.path("tokens"), &mint);
    assert!(out.status.success(), "{:?}", text(&out));
    let run = rig.path("tokens/demo/build.jwt");
    until(|| {
        let claims = adjudicate::claims(&fs::read_to_string(&run).unwrap());
        (claims["exp"].as_u64().unwrap() >= rig.now + 86400).then_some(())
    });
    more_passes(&api, 3);
    assert!(runner.running());
    let_go(&rig);
    let log = text(&runner.finish()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert_eq!(requests(&api, "/asks").len(), 1, "{log}");
    let report = requests(&api, "/asks").remove(0);
    assert_eq!(report.claims()["sub"], "night");
    assert_eq!(report.claims()["scopes"], crate::common::scopes("work"));
    assert!(
        report.header("authorization")
            == Some(&format!("Bearer {}", fs::read_to_string(run).unwrap()))
    );
    once(&log, DRAINING);
    once(&log, DRAINED);
}

#[test]
fn a_drain_with_nothing_running_exits_within_a_pass() {
    let rig = Rig::new();
    let (api, offer) = offering(&rig, &[], "next");
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    fs::write(offer, "").unwrap();
    runner.signal("TERM");
    let log = text(&runner.finish()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    assert!(requests(&api, DEMAND).len() <= 2, "{log}");
    once(&log, DRAINING);
    once(&log, DRAINED);
}

#[test]
fn a_drain_that_begins_as_a_pass_plans_its_starts_makes_none() {
    let rig = Rig::new();
    let state = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let (release, held) = mpsc::channel();
    let first = Cell::new(true);
    let api = StandIn::start(move |req, _| {
        if req.path == BOARD && first.replace(false) {
            held.recv_timeout(WAIT).unwrap();
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, BOARD, 1);
    runner.signal("TERM");
    release.send(()).unwrap();
    let log = text(&runner.finish()).1;
    assert!(requests(&api, "/starts").is_empty(), "{log}");
    once(&log, DRAINED);
}

#[test]
fn a_second_signal_exits_at_once_and_leaves_the_worker_running() {
    for second in ["TERM", "INT"] {
        let rig = Rig::new();
        hold_workers(&rig);
        let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
        let runner = rig.run_with(quick(&rig, &api), "1");
        held(&rig, &api);
        drain(&runner, &api);
        runner.signal(second);
        let log = text(&runner.finish()).1;
        once(&log, DRAINING);
        assert!(!log.contains(DRAINED), "{second}: {log}");
        assert!(requests(&api, "/asks").is_empty());
        let_go(&rig);
        calls(&api, "/asks", 1);
    }
}

const CARDS: [&str; 4] = ["--card", "A", "--card", "B"];

#[test]
fn a_motorcade_drains_names_the_card_it_left_and_frees_its_lock() {
    let rig = Rig::new();
    hold_workers(&rig);
    let state = rig.basic(vec![]);
    let (started, asked) = (Cell::new(false), Cell::new(false));
    let room = rig.path("home/room");
    let free = room.clone();
    let api = named::serve(move |req| {
        let path = req.path.as_str();
        started.set(started.get() || path.ends_with("/starts"));
        asked.set(asked.get() || path.ends_with("/asks"));
        match path {
            "/health" => health("0.2.11"),
            DEMAND => {
                let row = match started.get() {
                    false => lane("build", &["A", "B"], 1, 0),
                    true => lane("build", &["B"], u32::from(free.exists()), 0),
                };
                (200, json!({"lanes": [row]}).to_string())
            }
            BOARD if asked.get() => live(json!([card("B", "build")])),
            BOARD => live(json!([card("A", "build"), card("B", "build")])),
            _ => state.answer(req),
        }
    });
    let mut runner = rig.run_with_args(quick(&rig, &api), "1", &CARDS);
    held(&rig, &api);
    drain(&runner, &api);
    fs::write(room, "").unwrap();
    more_passes(&api, 3);
    assert!(runner.running());
    let_go(&rig);
    let log = text(&runner.finish()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{log}");
    assert_eq!(requests(&api, "/asks").len(), 1, "{log}");
    once(&log, DRAINING);
    once(&log, DRAINED);
    once(&log, "cm run: left unfinished: B\n");

    let state = rig.basic(vec![]);
    let api = named::serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        _ => state.answer(req),
    });
    let log = text(&rig.run_with_args(quick(&rig, &api), "1", &CARDS).finish()).1;
    assert!(log.contains("nothing live under A, B"), "{log}");
}

/// A motorcade for A that never finishes: its lane has no room.
pub(super) fn motorcade(rig: &Rig) -> (StandIn, Runner) {
    let state = rig.basic(vec![lane("build", &["A"], 0, 0)]);
    let api = named::serve(move |req| match req.path.as_str() {
        "/health" => health("0.2.11"),
        BOARD => live(json!([card("A", "build")])),
        _ => state.answer(req),
    });
    let runner = rig.run_with_args(quick(rig, &api), "1", &["--card", "A"]);
    calls(&api, BOARD, 1);
    (api, runner)
}

fn waiting_at(rig: &Rig) -> Option<u64> {
    rig.status()["waiting_at"].as_u64()
}

#[test]
fn a_loop_waiting_for_a_motorcade_with_nothing_running_exits_and_leaves_it_alone() {
    let rig = Rig::new();
    let (api, active) = motorcade(&rig);
    let (standing, _) = offering(&rig, &["next"], "next");
    let runner = rig.run(&standing, "60");
    let at = until(|| waiting_at(&rig));
    assert!(at >= rig.now);
    runner.signal("TERM");
    let log = text(&runner.finish()).1;
    once(&log, DRAINED);
    let held = format!("for A, called with \"{WORDS}\"");
    assert!(log.contains(&held), "{log}");
    assert!(standing.requests().is_empty(), "{log}");
    calls(&api, BOARD, requests(&api, BOARD).len() + 2);
    // The motorcade writes the same file, and neither drops what the other says.
    let status = rig.status();
    assert_eq!(status["waiting_at"], json!(at));
    assert!(status["demand_at"].as_u64() >= Some(rig.now), "{status}");
    active.stop();
}

/// The wait is not worth ending over a status file it cannot read.
#[test]
fn a_loop_waiting_for_a_motorcade_waits_on_past_a_broken_status_file() {
    let rig = Rig::new();
    let (api, _) = offering(&rig, &[], "next");
    let runner = rig.run_with(quick(&rig, &api), "1");
    calls(&api, DEMAND, 2);
    let lock = fs::File::open(rig.path("state/cm/demo/passes.lock")).unwrap();
    lock.lock().unwrap();
    fs::write(rig.path("settings.toml.status.json"), "{").unwrap();
    thread::sleep(Duration::from_millis(500));
    drop(lock);
    more_passes(&api, 2);
    let log = text(&runner.stop()).1;
    once(
        &log,
        "cm run: the status file does not say this loop waits: ",
    );
}

/// With a worker of its own the loop waits on, whether or not the motorcade ends meanwhile.
#[test]
fn a_loop_waiting_for_a_motorcade_sees_its_own_worker_through() {
    for ends in [false, true] {
        let rig = Rig::new();
        hold_workers(&rig);
        let (standing, offer) = offering(&rig, &["first"], "next");
        let mut runner = rig.run_with(quick(&rig, &standing), "1");
        held(&rig, &standing);
        let (_api, active) = motorcade(&rig);
        until(|| waiting_at(&rig));
        fs::write(offer, "").unwrap();
        runner.signal("TERM");
        thread::sleep(Duration::from_millis(500));
        assert!(runner.running());
        let active = if ends {
            active.stop();
            more_passes(&standing, 2);
            None
        } else {
            Some(active)
        };
        assert!(runner.running());
        let_go(&rig);
        let log = text(&runner.finish()).1;
        assert_eq!(requests(&standing, "/starts").len(), 1, "{log}");
        assert_eq!(requests(&standing, "/asks").len(), 1, "{log}");
        once(&log, DRAINING);
        once(&log, DRAINED);
        if let Some(mut active) = active {
            assert!(active.running());
            active.stop();
        }
    }
}
