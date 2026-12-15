use super::*;

const IDLE: &str = "cm run: idle: build nothing claimable for 0m";

/// The lane is idle for passes 1 and 2, has a card working on passes 3 and 4, and is idle
/// again from pass 5. `other` has no runner settings, so the loop starts no workers for it.
#[test]
fn an_idle_lane_is_said_once_per_idle_stretch() {
    let rig = Rig::new();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!("[run]\nidle_minutes = 0\n{settings}"));
    let state = rig.basic(vec![lane("build", &[], 10, 0), lane("other", &[], 10, 0)]);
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
