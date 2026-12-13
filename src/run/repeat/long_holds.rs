//! Run complete passes against the stand-in with a day's uptime. A child test
//! keeps its API address and stub gauge isolated without a clock knob in cm.

#[path = "../../../tests/common/stand_in.rs"]
mod stand_in;

use super::*;
use crate::run::{AGE, pass};
use serde_json::json;
use stand_in::{StandIn, problem};
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

const PASSES: usize = 19;

#[tokio::test]
async fn read_outages_keep_one_notice_and_failed_sends_still_stall() {
    if std::env::var_os("CM_TEST_LONG_HOLDS").is_some() {
        run_passes().await;
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("demo")).unwrap();
    for scope in ["run", "read"] {
        fs::write(root.join(format!("demo/{scope}.jwt")), "test").unwrap();
    }
    let tool = root.join("codexbar");
    fs::write(&tool, "#!/bin/sh\ncat gauge\n").unwrap();
    fs::set_permissions(tool, fs::Permissions::from_mode(0o755)).unwrap();
    let gauge = root.join("gauge");
    let number = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/demand") {
            number.set(number.get() + 1);
        }
        let n = number.get();
        let path = req.path.rsplit('/').next().unwrap();
        if matches!((n, path), (9, "demand") | (12, "events") | (15, "board")) {
            return (503, problem("store", "unavailable"));
        }
        let body = match path {
            "demand" => {
                let reading = match n {
                    3 => r#"[{"usage":{"secondary":{"usedPercent":98}}}]"#,
                    6 => "unreadable",
                    17.. => r#"[{"usage":{"secondary":{"usedPercent":0}}}]"#,
                    _ => {
                        r#"[{"usage":{"secondary":{"usedPercent":99,"resetsAt":"2030-01-01T00:00:00Z"}}}]"#
                    }
                };
                fs::write(&gauge, reading).unwrap();
                let lane = |name, cards: &[&str], capacity| {
                    json!({
                        "lane":name,"claimable":cards,"capacity_left":capacity,
                        "starts_pending":0,"starts_unclaimed":0
                    })
                };
                let mut lanes = vec![lane("one", &["alpha"], 1), lane("paused", &["skip"], 1)];
                if n < 17 {
                    lanes.push(lane("two", &["beta", "gamma"], 0));
                } else if n == PASSES {
                    lanes.push(lane("two", &["pending", "confirmed"], 2));
                }
                json!({"lanes":lanes})
            }
            "events" => {
                let mut entries = vec![
                    json!({"seq":1,"at":tokens::now() - 2 * AGE,"actor":"test","verb":"create"}),
                ];
                if n == PASSES {
                    entries.push(json!({"seq":2,"at":tokens::now(),"actor":"test","verb":"start","lane":"TWO","launch":"pending"}));
                }
                json!({"lineage":"l","page":"all","entries":entries})
            }
            "board" => {
                let cost =
                    json!({"input_tokens":0,"cached_input_tokens":0,"output_tokens":0,"unknown":0});
                json!({"lanes":[{"lane":"paused","paused":true}],"cards":[],"forces":0,
                    "preflight_rejections":0,"costs":{"work":cost,"preflight":cost,"gate":cost,
                    "triage":cost,"waste":cost}})
            }
            // This start is confirmed even though its local clone fails.
            "starts" if req.path.ends_with("/two/starts") => {
                json!({"lane":"two","launch":req.json()["launch"]})
            }
            "starts" => return (503, problem("store", "start unavailable")),
            "stalls" => {
                json!({"repeated":false,"receipt":{"kind":"filed","bug":"bug"},"opened":[]})
            }
            "health" => json!({"version":"0.1.0","schema":1,"min_client":"0.20.0","copy_age":0}),
            _ => return (404, problem("no_path", "unexpected request")),
        };
        (200, body.to_string())
    });

    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "run::repeat::long_holds::read_outages_keep_one_notice_and_failed_sends_still_stall",
            "--nocapture",
        ])
        .current_dir(root)
        .env_clear()
        .env("CM_TEST_LONG_HOLDS", "1")
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", root)
        .env("CM_PATIENCE_SECONDS", "0")
        .env("XDG_STATE_HOME", root)
        .env("HOME", root)
        .env("PATH", format!("{}:/usr/bin:/bin", root.display()))
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let notices: Vec<_> = stderr
        .lines()
        .filter(|s| s.starts_with("cm run: owner notice:"))
        .collect();
    assert_eq!(notices.len(), 1, "{stderr}");
    for name in ["codex", "alpha", "beta", "gamma"] {
        assert!(notices[0].contains(name), "{stderr}");
    }
    assert!(!notices[0].contains("skip"));
    for read in ["demand", "events", "board"] {
        assert!(stderr.contains(&format!("cm run: {read}:")), "{stderr}");
    }
    assert!(stderr.contains("git clone"), "{stderr}");
    let requests = api.requests();
    let passes: Vec<_> = requests.split_inclusive(|r| r.path == "/health").collect();
    assert_eq!(passes.len(), PASSES, "{stderr}");
    for (index, pass) in passes.iter().enumerate() {
        let n = index + 1;
        let count = |suffix: &str| pass.iter().filter(|r| r.path.ends_with(suffix)).count();
        assert_eq!(
            count("/one/starts"),
            usize::from(n >= 17),
            "pass {n}: {stderr}"
        );
        assert_eq!(
            count("/two/starts"),
            usize::from(n == PASSES),
            "pass {n}: {stderr}"
        );
        assert_eq!(count("/stalls"), usize::from(n >= 17), "pass {n}: {stderr}");
        for req in pass.iter().filter(|r| r.path.ends_with("/stalls")) {
            assert_eq!(req.json()["card"], "alpha");
        }
    }
}

async fn run_passes() {
    let mut table = "[files]\n\"template/worker\" = \"worker.md\"\n".to_owned();
    let mut settings = "[harnesses]\ncodex-exec = [\"unused\"]\n".to_owned();
    for lane in ["one", "two"] {
        table.push_str(&format!(r#"
[[lanes]]
worker = "model"
kit = {{ harness = "codex-exec", model = "model", effort = "high", recipe = {{ template = "worker", rules = [], skills = [] }} }}
limits = {{ capacity = 2, lease = 3600, attempts = 3 }}
lane = {{ name = "{lane}", asks = 2, preflight = false, after = [], adopts = false }}
"#));
        settings.push_str(&format!(
            r#"
[lanes.{lane}]
origin = "/unused"
worktrees = "trees"
logs = "logs"
"#
        ));
    }
    fs::write("lanes.toml", table).unwrap();
    fs::write("settings.toml", settings).unwrap();
    let config = Config::read(Path::new("lanes.toml"), Path::new("settings.toml")).unwrap();
    let epoch = "demo".parse().unwrap();
    let ctx = Ctx {
        epoch: None,
        json: false,
    };
    let mut history = History::open(&epoch).unwrap();
    let mut interrupt = Interrupt::Listening(signal(SignalKind::interrupt()).unwrap());
    let mut notices = Notices::default();
    let mut setups = SetupLanes::default();
    for _ in 0..PASSES {
        let work = Pass {
            config: Ok(&config),
            notices: &mut notices,
            interrupt: &mut interrupt,
            setups: &mut setups,
            history: &mut history,
            printed: &mut BTreeSet::new(),
            began: SystemTime::now(),
            uptime: Duration::from_secs(AGE + 1),
            every: Duration::from_secs(1),
        };
        pass(&ctx, &epoch, Mode::Loop(work)).await.unwrap();
    }
}
