use super::*;

const IDLE: &str = "cm run: idle: build nothing claimable for 0m";

/// The lane is idle for passes 1 and 2, has a card working on passes 3 and 4, and is idle
/// again from pass 5. `other` is paused by the settings and `person` has no row here that the
/// loop starts workers for, so neither is said.
#[test]
fn an_idle_lane_is_said_once_per_idle_stretch() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("other", "codex-exec", "model-a", "high"),
    ]);
    rig.settings(&format!(
        "[run]\nidle_minutes = 0\n{}[lanes.other]\nceiling = 0\n",
        default_harnesses()
    ));
    let lanes = ["build", "other", "person"].map(|name| lane(name, &[], 10, 0));
    let state = rig.basic(lanes.to_vec());
    let passes = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        let path = req.path.split('?').next().unwrap();
        if path == DEMAND {
            passes.set(passes.get() + 1);
        }
        if path == BOARD && (3..=4).contains(&passes.get()) {
            let mut board = board(json!([]));
            board["cards"] = json!([{"card": "one", "state": "working", "lane": "Build",
                "waits_on": [], "stale": []}]);
            return (200, board.to_string());
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, DEMAND, 7);
    let log = text(&runner.stop()).1;
    let mut pass = 0;
    let mut said = Vec::new();
    for line in run_lines(&log) {
        if line.starts_with(PASS_LINE) {
            pass += 1;
        } else if line.starts_with("cm run: idle:") {
            // The message, then the lane as a tracing field.
            assert_eq!(line, format!("{IDLE} lane=\"build\""), "{log}");
            said.push(pass);
        }
    }
    assert_eq!(said, [1, 5], "{log}");
}
