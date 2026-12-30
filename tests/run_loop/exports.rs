//! What the loop's log says when cm's own spans don't reach their collector.
use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Nothing listens there.
const NOWHERE: &str = "http://127.0.0.1:1";

/// Waits for the test to name its lane, then sends a span through the relay. It keeps only the names
/// of the loop's trace variables: whoever runs the tests can have secrets in the environment.
const HELD: &str = r#"#!/bin/sh
env | sed -n 's/^\(CM_TRACES[A-Z_]*\)=.*/\1/p; /^OTEL_LOGS_EXPORTER=none$/p' > env-seen
lane=$(basename "$(dirname "$PWD")")
until [ -e "$HOME/go-$lane" ]; do
  # The test has ended without it.
  [ -d "$HOME" ] || exit 1
  sleep .05
done
exec worker "$@"
"#;

/// A model lane for each of `lanes` with a card of its own, and `telemetry` in the settings.
fn held_workers(lanes: &[&str], telemetry: &str) -> (Rig, StandIn) {
    let rig = Rig::new();
    let kits: Vec<_> = (lanes.iter())
        .map(|lane| (*lane, "codex-exec", "model-a", "high"))
        .collect();
    rig.configure(&kits);
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&(settings + "\n[telemetry]\n" + telemetry));
    common::executable(&rig.path("bin/worker"), trace::WORKER);
    common::executable(&rig.path("bin/harness"), HELD);
    let api = rig.basic(lanes.iter().map(|name| lane(name, &[name], 1, 0)).collect());
    (rig, api.serve())
}

/// The loop's command, its traces sent where nothing answers.
pub(super) fn to_nowhere(rig: &Rig, api: &StandIn) -> Command {
    let mut command = rig.cmd(api);
    command
        .env(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            format!("{NOWHERE}?key=secret"),
        )
        .env("OTEL_EXPORTER_OTLP_HEADERS", "authorization=secret");
    command
}

fn files(rig: &Rig) -> Vec<PathBuf> {
    let Ok(dir) = fs::read_dir(rig.path("state/cm/demo/trace-exports")) else {
        return Vec::new();
    };
    dir.flat_map(|key| fs::read_dir(key.unwrap().path()).unwrap())
        .map(|entry| entry.unwrap().path())
        .collect()
}

/// Waits until the loop has read and removed every worker's file.
pub(super) fn taken(rig: &Rig) {
    until(|| files(rig).is_empty().then_some(()));
}

fn passes(api: &StandIn, more: usize) {
    let seen = requests(api, DEMAND).len();
    calls(api, DEMAND, seen + more);
}

fn lines(log: &str) -> Vec<&str> {
    messages(log)
        .filter(|line| line.contains("trace"))
        .collect()
}

pub(super) fn one_outage(log: &str) {
    assert!(!log.contains("secret"), "{log}");
    let lines = lines(log);
    assert_eq!(lines.len(), 1, "{log}");
    let start = format!("cm run: traces don't arrive at {NOWHERE}/v1/traces: ");
    assert!(
        lines[0].len() > start.len() && lines[0].starts_with(&start),
        "{log}"
    );
}

#[test]
fn three_refused_exports_of_several_workers_and_one_that_arrives_are_two_lines() {
    let own = Arc::new(AtomicUsize::new(0));
    let count = own.clone();
    let otlp = StandIn::start(move |req, _| {
        // The relay's never arrive, and count for nothing.
        let relayed = String::from_utf8_lossy(&req.body).contains("worker.interaction");
        let refused = relayed || count.fetch_add(1, Ordering::Relaxed) < 3;
        (if refused { 503 } else { 200 }, "private reply")
    });
    let lanes = ["one", "two", "three", "four"];
    let telemetry = format!(
        "traces_endpoint = \"{}/v1/traces?key=runner-only-query\"\n\
         headers_file = \"runner-only-headers\"\n",
        otlp.url
    );
    let (rig, api) = held_workers(&lanes, &telemetry);
    common::executable(&rig.path("runner-only-headers"), "x-key=runner-only-file\n");
    let mode = std::os::unix::fs::PermissionsExt::from_mode(0o600);
    fs::set_permissions(rig.path("runner-only-headers"), mode).unwrap();
    let mut command = rig.cmd(&api);
    // Each worker sends its spans in one export, as it ends.
    command
        .env("OTEL_BSP_SCHEDULE_DELAY", "60000")
        .env("EXPORT_STATUS", "502");
    let runner = rig.run_with(command, "1");
    let claims = calls(&api, "/claims", lanes.len());
    for (ended, lane) in lanes.iter().enumerate() {
        assert_eq!(own.load(Ordering::Relaxed), ended);
        fs::write(rig.path(&format!("home/go-{lane}")), "").unwrap();
        until(|| (files(&rig).len() == lanes.len() - ended - 1).then_some(()));
    }
    calls(&api, "/asks", lanes.len());
    passes(&api, 2);
    let log = text(&runner.stop()).1;
    let address = format!("{}/v1/traces", otlp.url);
    assert_eq!(
        lines(&log),
        [
            format!(
                "cm run: traces don't arrive at {address}: Operation failed: 503 Service \
                 Unavailable"
            ),
            format!("cm run: traces arrive at {address} again, 3 exports failed in between"),
        ],
        "{log}"
    );
    assert!(
        !log.contains("runner-only-") && !log.contains("private"),
        "{log}"
    );
    let sent = otlp.requests();
    // The loop also flushes its pass and API spans when it stops.
    assert_eq!(sent.len(), 2 * lanes.len() + 1);
    for request in sent {
        assert_eq!(request.path, "/v1/traces?key=runner-only-query");
        assert_eq!(request.header("x-key"), Some("runner-only-file"));
    }
    // A cm its harness runs has no file to write to.
    for claim in claims {
        let body = claim.json();
        let (card, launch) = (body["card"].as_str(), body["launch"].as_str());
        let tree = format!("trees.noindex/{}/{}", card.unwrap(), launch.unwrap());
        let env = fs::read_to_string(rig.path(&tree).join("env-seen")).unwrap();
        assert_eq!(env, "OTEL_LOGS_EXPORTER=none\n");
    }
}

#[test]
fn without_a_collector_two_workers_make_one_line_while_they_run_and_both_report() {
    let lanes = ["one", "two"];
    let telemetry = format!("traces_endpoint = \"{NOWHERE}/v1/traces?key=secret\"\n");
    let (rig, api) = held_workers(&lanes, &telemetry);
    let start = || {
        let mut command = rig.cmd(&api);
        command
            .env("OTEL_BSP_SCHEDULE_DELAY", "50")
            .env("EXPORT_STATUS", "502");
        rig.run_with(command, "1")
    };
    let runner = start();
    calls(&api, "/claims", 2);
    // Each has left the path of its log and at least one result.
    until(|| {
        let left = files(&rig);
        let failed = |path: &PathBuf| fs::read_to_string(path).unwrap().lines().count() > 1;
        (left.len() == 2 && left.iter().all(failed)).then_some(())
    });
    passes(&api, 3);
    // The workers outlive this loop, and the next takes the rest of what they leave.
    let first = text(&runner.stop()).1;
    one_outage(&first);
    let runner = start();
    for lane in lanes {
        fs::write(rig.path(&format!("home/go-{lane}")), "").unwrap();
    }
    calls(&api, "/asks", 2);
    taken(&rig);
    passes(&api, 2);
    one_outage(&text(&runner.stop()).1);
    assert_eq!(requests(&api, "/asks").len(), 2);
}

#[test]
fn a_ship_workers_failed_export_reaches_the_loops_log() {
    let rig = Rig::new();
    ship::configure(&rig, 1);
    let state = rig.basic(vec![lane("ship", &["change~ship~1"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        if path.ends_with("/ship/claims") {
            return ship::ship_claim("change~ship~1", "gate", "o/r", &"0".repeat(40));
        }
        if path.contains("/cards/") {
            return ship::gate(path.rsplit('/').next().unwrap());
        }
        state.answer(req)
    });
    let runner = rig.run_with(to_nowhere(&rig, &api), "1");
    // The commit it should merge is nowhere, so it gives the claim back.
    calls(&api, "/release", 1);
    taken(&rig);
    passes(&api, 2);
    one_outage(&text(&runner.stop()).1);
}
