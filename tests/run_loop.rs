//! Run the actual loop and its workers with a local Git origin and a stand-in API.

mod common;

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::*;
use serde_json::{Value, json};

const DEMAND: &str = "/v1/epochs/demo/demand";
const EVENTS: &str = "/v1/epochs/demo/events";
const WAIT: Duration = Duration::from_secs(10);
const HARNESS: &str = r#"
cat > packet-seen
printf 'kit=%s %s profile=%s\n' "$1" "$2" "${CLAUDE_CONFIG_DIR:-none}"
printf 'stderr from harness\n' >&2
if [ -f "$HOME/hold-worker" ]; then
    touch worker-ready
    i=0
    while [ ! -f "$HOME/let-worker-finish" ] && [ "$i" -lt 100 ]; do
        sleep .05
        i=$((i + 1))
    done
fi
printf '{"ask":"test worker finished"}' > .cm/result.json
"#;

struct Rig {
    dir: tempfile::TempDir,
    checkout: PathBuf,
    key: PathBuf,
    now: u64,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let checkout = repository(dir.path(), &[("source", "from the checkout\n")]);
        let rig = Self {
            checkout,
            key: dir.path().join("tokens/signing.pem"),
            now: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            dir,
        };
        for scope in ["run", "read"] {
            token(&rig.path("tokens"), "demo", scope, None);
        }
        fs::create_dir(rig.path("home")).unwrap();
        tool(&rig.path("bin"), "harness", HARNESS);
        rig.configure(&[("build", "codex-exec", "model-a", "high")]);
        rig
    }

    fn path(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    fn configure(&self, lanes: &[(&str, &str, &str, &str)]) {
        self.lane_table(lanes);
        let mut settings = default_harnesses();
        for (lane, ..) in lanes {
            let file = self.path(&format!("tokens/demo/{lane}.jwt"));
            if !file.exists() {
                token(&self.path("tokens"), "demo", "work", Some(lane));
            }
            settings.push_str(&self.lane_settings(lane, ""));
        }
        self.settings(&settings);
    }

    fn lane_table(&self, lanes: &[(&str, &str, &str, &str)]) {
        let mut text = "[files]\n\"template/worker\" = \"recipes/worker.md\"\n".to_owned();
        for (lane, harness, model, effort) in lanes {
            text.push_str(&format!(
                r#"
[[lanes]]
worker = "model"
kit = {{ harness = "{harness}", model = "{model}", effort = "{effort}", recipe = {{ template = "worker", rules = [], skills = [] }} }}
limits = {{ capacity = 10, lease = 3600, attempts = 3 }}
lane = {{ name = "{lane}", asks = 2, preflight = false, after = [], adopts = false }}
"#
            ));
        }
        fs::write(self.path("lanes.toml"), text).unwrap();
    }

    fn lane_settings(&self, lane: &str, extra: &str) -> String {
        self.lane_checkout(lane, &self.checkout, extra)
    }

    fn lane_checkout(&self, lane: &str, checkout: &Path, extra: &str) -> String {
        format!(
            "\n[lanes.{lane}]\ncheckout = {checkout:?}\nworktrees = \"trees/{lane}\"\nlogs = \"logs/{lane}\"\n{extra}\n",
        )
    }

    fn settings(&self, text: &str) {
        fs::write(self.path("settings.toml"), text).unwrap();
    }

    fn cmd(&self, api: &StandIn) -> Command {
        self.command(api, Path::new(env!("CARGO_BIN_EXE_cm")))
    }

    fn command(&self, api: &StandIn, exe: &Path) -> Command {
        let mut command = Command::new(exe);
        command
            .current_dir(self.dir.path())
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", "tokens")
            .env("CM_PATIENCE_SECONDS", "3")
            .env("HOME", self.path("home"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .args(["--epoch", "demo", "run"]);
        command
    }

    fn run(&self, api: &StandIn, every: &str) -> Runner {
        self.run_with(self.cmd(api), every)
    }

    fn run_with(&self, mut command: Command, every: &str) -> Runner {
        let child = command
            .args(["--loop", "--every", every, "--key"])
            .arg(&self.key)
            .args(["--lanes", "lanes.toml", "--settings", "settings.toml"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        Runner(Some(child))
    }

    fn basic(&self, lanes: Vec<Value>) -> Api {
        let base = sh(&self.checkout, &["rev-parse", "HEAD"]);
        Api {
            demand: json!({ "lanes": lanes }),
            events: vec![json!({"seq": 1, "at": self.now, "actor": "t", "verb": "create"})],
            base,
            copy_age: Some(0),
        }
    }

    fn assert_worker(&self, req: &Request, lane: &str, card: &str, kit: &str, profile: &str) {
        let body = req.json();
        assert_eq!(body["card"], card);
        let launch = body["launch"].as_str().unwrap();
        let tree = self.path(&format!("trees/{lane}/{launch}"));
        let log = self.path(&format!("logs/{lane}/{launch}.log"));
        assert_eq!(
            fs::read_to_string(tree.join("source")).unwrap(),
            "from the checkout\n"
        );
        assert_eq!(
            fs::read_to_string(tree.join("packet-seen")).unwrap(),
            "Do the work.\n"
        );
        let log = fs::read_to_string(log).unwrap();
        assert!(
            log.contains(&format!("kit={kit} profile={profile}")),
            "{log}"
        );
        assert!(log.contains("stderr from harness"), "{log}");
        assert_eq!(
            sh(
                &tree,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"]
            ),
            sh(
                &self.checkout,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"]
            ),
        );
    }
}

fn default_harnesses() -> String {
    r#"
[harnesses]
codex-exec = ["harness", "{model}", "{effort}"]
claude-p = ["harness", "{model}", "{effort}"]
"#
    .to_owned()
}

struct Runner(Option<Child>);

impl Runner {
    fn interrupt(&self) {
        // Negative PID targets the loop's process group, as a terminal's interrupt does.
        let group = format!("-{}", self.0.as_ref().unwrap().id());
        assert!(
            Command::new("kill")
                .args(["-s", "INT", "--", &group])
                .status()
                .unwrap()
                .success()
        );
    }

    fn finish(mut self) -> Output {
        let child = self.0.as_mut().unwrap();
        until(|| child.try_wait().unwrap().is_some().then_some(()));
        let out = self.0.take().unwrap().wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
        out
    }

    fn stop(self) -> Output {
        self.interrupt();
        self.finish()
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn until<T>(mut condition: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = condition() {
            return value;
        }
        assert!(start.elapsed() < WAIT, "timed out waiting for the runner");
        thread::sleep(Duration::from_millis(10));
    }
}

fn calls(api: &StandIn, suffix: &str, count: usize) -> Vec<Request> {
    until(|| {
        let calls = requests(api, suffix);
        (calls.len() >= count).then_some(calls)
    })
}

fn requests(api: &StandIn, suffix: &str) -> Vec<Request> {
    api.requests()
        .into_iter()
        .filter(|req| req.path.split('?').next().unwrap().ends_with(suffix))
        .collect()
}

fn lane(name: &str, cards: &[&str], room: u32, pending: u32) -> Value {
    json!({"lane": name, "claimable": cards, "capacity_left": room, "starts_pending": pending,
        "starts_unclaimed": 0})
}

struct Api {
    demand: Value,
    events: Vec<Value>,
    base: String,
    copy_age: Option<u64>,
}

impl Api {
    fn serve(self) -> StandIn {
        StandIn::start(move |req, _| self.answer(req))
    }

    fn answer(&self, req: &Request) -> (u16, String) {
        let path = req.path.split('?').next().unwrap();
        let lane = path.split('/').nth(5).unwrap_or_default();
        let body = match path {
            DEMAND => self.demand.clone(),
            EVENTS => json!({"lineage": "l-1", "page": "all", "entries": self.events}),
            "/health" => {
                let mut health: Value = serde_json::from_str(HEALTH).unwrap();
                if let Some(age) = self.copy_age {
                    health["copy_age"] = json!(age);
                }
                health
            }
            "/v1/copies" => json!({"copy": "copy-1", "at": 1}),
            p if p.ends_with("/starts") => json!({"lane": lane, "launch": req.json()["launch"]}),
            p if p.ends_with("/claims") => {
                let card = req.json()["card"].as_str().unwrap().to_owned();
                assert_eq!(req.json()["base"], self.base);
                json!({"kind": "claimed", "repeated": false, "claim": format!("claim-{card}"),
                    "card": card, "card_kind": "work", "generation": 1,
                    "lease_until": 4_000_000_000u64, "packet": "Do the work.\n", "pins": [],
                    "target": {"repository": "o/r", "branch": format!("card/demo/{card}"),
                        "base": {"from": "client", "commit": self.base}}})
            }
            p if p.ends_with("/asks") => {
                let claim = p.split('/').nth(5).unwrap();
                let card = claim.strip_prefix("claim-").unwrap();
                json!({"repeated": false, "receipt": {"kind": "asked", "card": card, "bug": "bug-1"}, "opened": []})
            }
            p if p.ends_with("/faults") || p.ends_with("/stalls") => {
                json!({"repeated": false, "receipt": {"kind": "filed", "bug": "bug-1"}, "opened": []})
            }
            _ => return (404, problem("no_path", "no such route")),
        };
        (200, body.to_string())
    }
}

fn create(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
}

#[test]
fn a_counted_card_runs_cm_work_from_its_checkout_with_the_lane_kit() {
    let rig = Rig::new();
    let api = rig.basic(vec![
        lane("build", &["card-1"], 1, 0),
        lane("ship", &["gate-1"], 1, 0),
    ]);
    let logs = rig.path("logs/build");
    let trees = rig.path("trees/build");
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/build/starts") {
            let body = req.json();
            let launch = body["launch"].as_str().unwrap();
            create(&logs);
            fs::write(logs.join(format!("{launch}.log")), "earlier output\n").unwrap();
        }
        if req.path.ends_with("/build/claims") {
            let body = req.json();
            let launch = body["launch"].as_str().unwrap();
            let status = Command::new("git")
                .current_dir(trees.join(launch))
                .args(["symbolic-ref", "-q", "HEAD"])
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert_eq!(
                status.code(),
                Some(1),
                "HEAD must be detached before claiming"
            );
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let out = runner.stop();
    let started = requests(&api, "/starts");
    let claims = requests(&api, "/claims");
    assert_eq!(started.len(), 1);
    assert_eq!(claims.len(), 1);
    assert!(started[0].path.ends_with("/build/starts"));
    assert!(claims[0].path.ends_with("/build/claims"));
    assert_eq!(started[0].json()["launch"], claims[0].json()["launch"]);
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
    let launch = started[0].json()["launch"].as_str().unwrap().to_owned();
    let log = fs::read_to_string(rig.path(&format!("logs/build/{launch}.log"))).unwrap();
    assert!(log.starts_with("earlier output\n"), "{log}");
    let stdout = text(&out).0;
    let (fields, path) = stdout.trim().split_once(" worktree=").unwrap();
    assert_eq!(
        fields,
        format!("lane=build launch={launch} card=card-1 profile=-")
    );
    assert_eq!(
        Path::new(path).canonicalize().unwrap(),
        rig.path(&format!("trees/build/{launch}"))
            .canonicalize()
            .unwrap()
    );
}

fn start_event(seq: u64, lane: &str, at: u64) -> Value {
    json!({"seq": seq, "at": at, "actor": "run", "verb": "start",
        "lane": lane, "launch": format!("old-{seq}")})
}

#[test]
fn capacity_pending_starts_and_the_hourly_ceiling_bound_launches() {
    let rig = Rig::new();
    rig.configure(&[
        ("room", "codex-exec", "model-a", "high"),
        ("hour", "codex-exec", "model-a", "high"),
        ("full", "codex-exec", "model-a", "high"),
        ("ceiling", "codex-exec", "model-a", "high"),
        ("over", "codex-exec", "model-a", "high"),
    ]);
    let mut api = rig.basic(vec![
        lane("room", &["pending", "card-1", "over-capacity"], 2, 1),
        lane("hour", &["card-2", "over-hour"], 8, 0),
        lane("full", &["no-room"], 0, 0),
        lane("ceiling", &["at-ceiling"], 8, 0),
        lane("over", &["over-ceiling"], 8, 0),
    ]);
    let mut seq = 2;
    for (name, count) in [("HOUR", 5), ("ceiling", 6), ("over", 7)] {
        for _ in 0..count {
            api.events.push(start_event(seq, name, rig.now - 60));
            seq += 1;
        }
    }
    // A start at the hour boundary is out, but the five starts above are in.
    api.events.push(start_event(seq, "hour", rig.now - 3600));
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 2);
    runner.stop();
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 2);
    assert!(starts[0].path.ends_with("/room/starts"));
    assert!(starts[1].path.ends_with("/hour/starts"));
    let mut cards: Vec<_> = requests(&api, "/claims")
        .iter()
        .map(|req| req.json()["card"].as_str().unwrap().to_owned())
        .collect();
    cards.sort();
    assert_eq!(cards, ["card-1", "card-2"]);
}

#[test]
fn aged_unclaimed_starts_are_counted_for_the_hour_and_eligible_for_faults() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["card-1"], 2, 0)]);
    for seq in 2..8 {
        api.events.push(start_event(seq, "build", rig.now - 600));
    }
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    runner.stop();
    assert!(requests(&api, "/starts").is_empty());
    let faults = requests(&api, "/faults");
    assert_eq!(faults.len(), 1);
    assert!(
        faults[0].json()["reason"]
            .as_str()
            .unwrap()
            .contains("within ten minutes")
    );
}

#[test]
fn claude_profiles_are_per_worker_and_invalid_profiles_refuse_only_their_lane() {
    let rig = Rig::new();
    rig.configure(&[
        ("absent", "claude-p", "model-b", "low"),
        ("memory", "claude-p", "model-b", "low"),
        ("slash", "claude-p", "model-b", "low"),
        ("claudebuild", "claude-p", "model-b", "low"),
        ("build", "codex-exec", "model-a", "high"),
    ]);
    // The reserved name and the slash must be refused even when the directory exists.
    for dir in ["account", "memory", "nested/profile"] {
        create(&rig.path(&format!("home/.claude-{dir}")));
    }
    rig.settings(
        &[
            default_harnesses(),
            rig.lane_settings("absent", r#"profile = "missing""#),
            rig.lane_settings("memory", r#"profile = "memory""#),
            rig.lane_settings("slash", r#"profile = "nested/profile""#),
            rig.lane_settings("claudebuild", r#"profile = "account""#),
            rig.lane_settings("build", ""),
        ]
        .concat(),
    );
    let api = rig
        .basic(vec![
            lane("absent", &["absent-card"], 1, 0),
            lane("memory", &["memory-card"], 1, 0),
            lane("slash", &["slash-card"], 1, 0),
            lane("claudebuild", &["claude-card"], 1, 0),
            lane("build", &["card-1"], 1, 0),
        ])
        .serve();
    let mut command = rig.cmd(&api);
    command.env("CLAUDE_CONFIG_DIR", rig.path("home/.claude-parent"));
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 2);
    let out = runner.stop();
    let (stdout, stderr) = text(&out);
    assert!(
        stderr.contains("absent:") && stderr.contains(".claude-missing"),
        "{stderr}"
    );
    assert!(
        stderr.contains("memory: refused Claude profile \"memory\""),
        "{stderr}"
    );
    assert!(
        stderr.contains("slash: refused Claude profile \"nested/profile\""),
        "{stderr}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.contains("card=claude-card profile=account"))
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.contains("card=card-1 profile=-"))
    );
    assert_eq!(requests(&api, "/starts").len(), 2);
    let profile = std::path::absolute(rig.path("home/.claude-account")).unwrap();
    for req in requests(&api, "/claims") {
        if req.path.ends_with("/claudebuild/claims") {
            rig.assert_worker(
                &req,
                "claudebuild",
                "claude-card",
                "model-b low",
                profile.to_str().unwrap(),
            );
        } else {
            rig.assert_worker(&req, "build", "card-1", "model-a high", "none");
        }
    }
}

#[test]
fn each_bad_lane_names_its_reason_and_the_good_lane_starts() {
    let rig = Rig::new();
    rig.configure(&[
        ("uncommanded", "missing", "model-a", "high"),
        ("unconfigured", "codex-exec", "model-a", "high"),
        ("nongit", "codex-exec", "model-a", "high"),
        ("noorigin", "codex-exec", "model-a", "high"),
        ("build", "codex-exec", "model-a", "high"),
    ]);
    create(&rig.path("nongit"));
    create(&rig.path("noorigin"));
    sh(&rig.path("noorigin"), &["init", "-q"]);
    rig.settings(
        &[
            default_harnesses(),
            rig.lane_settings("uncommanded", ""),
            "\n[lanes.unconfigured]\nlogs = \"logs/unconfigured\"\n".to_owned(),
            rig.lane_checkout("nongit", &rig.path("nongit"), ""),
            rig.lane_checkout("noorigin", &rig.path("noorigin"), ""),
            rig.lane_settings("build", ""),
        ]
        .concat(),
    );
    let api = rig
        .basic(vec![
            lane("unlisted", &["unlisted-card"], 1, 0),
            lane("uncommanded", &["uncommanded-card"], 1, 0),
            lane("unconfigured", &["unconfigured-card"], 1, 0),
            lane("nongit", &["nongit-card"], 1, 0),
            lane("noorigin", &["noorigin-card"], 1, 0),
            lane("build", &["card-1"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let out = runner.stop();
    let stderr = text(&out).1;
    for diagnosis in [
        "unlisted: no model row in the lane table",
        "uncommanded: harness missing has no command",
        "unconfigured: no checkout in settings, no worktrees in settings",
        "nongit: git",
        "not a git repository",
        "noorigin: git",
        "No such remote 'origin'",
    ] {
        assert!(stderr.contains(diagnosis), "{diagnosis}: {stderr}");
    }
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    assert!(starts[0].path.ends_with("/build/starts"));
}

#[test]
fn both_files_are_reread_for_the_next_pass() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["card-1", "card-2"], 2, 0)]);
    let (release, held) = mpsc::channel();
    let demands = AtomicUsize::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            if demands.fetch_add(1, Ordering::SeqCst) == 0 {
                held.recv_timeout(WAIT).unwrap();
            } else {
                return (
                    200,
                    json!({"lanes": [lane("build", &["card-3"], 1, 0)]}).to_string(),
                );
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "2");
    calls(&api, DEMAND, 1);
    rig.settings(
        &[
            "[harnesses]\ncodex-exec = [\"harness\", \"new-{model}\", \"{effort}\"]\n".to_owned(),
            rig.lane_settings("build", ""),
        ]
        .concat(),
    );
    rig.lane_table(&[("build", "codex-exec", "model-b", "low")]);
    release.send(()).unwrap();
    calls(&api, "/asks", 3);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 3);
    for claim in claims {
        let body = claim.json();
        let card = body["card"].as_str().unwrap();
        let kit = match card {
            "card-1" | "card-2" => "model-a high",
            "card-3" => "new-model-b low",
            _ => panic!("unexpected card {card}"),
        };
        rig.assert_worker(&claim, "build", card, kit, "none");
    }
}

#[test]
fn renewal_precedes_demand_and_a_due_admin_refuses_every_renewal() {
    for admin in [false, true] {
        let rig = Rig::new();
        if admin {
            token(&rig.path("tokens"), "demo", "admin", None);
        }
        let before: Vec<_> = fs::read_dir(rig.path("tokens/demo"))
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let contents = fs::read(&path).unwrap();
                (path, contents)
            })
            .collect();
        let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
        let api = StandIn::start(move |req, _| {
            if req.path == DEMAND {
                for (path, old) in &before {
                    let contents = fs::read(path).unwrap();
                    assert_eq!(
                        contents == *old,
                        admin,
                        "unexpected renewal state for {path:?}"
                    );
                    if path.ends_with("run.jwt") {
                        let token = std::str::from_utf8(&contents).unwrap().trim();
                        assert!(req.header("authorization") == Some(&format!("Bearer {token}")));
                    }
                }
            }
            api.answer(req)
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/asks", 1);
        let stderr = text(&runner.stop()).1;
        if admin {
            assert!(
                stderr.contains("renewal:") && stderr.contains("is an admin token"),
                "{stderr}"
            );
        } else {
            assert!(stderr.is_empty(), "{stderr}");
        }
    }
}

#[test]
fn a_failed_duty_keeps_the_daily_copy_and_later_passes_running() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["card-1"], 0, 0)]);
    api.events[0]["at"] = json!(rig.now - 90_000);
    api.copy_age = None;
    let demands = AtomicUsize::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && demands.fetch_add(1, Ordering::SeqCst) == 0 {
            return (503, problem("store", "demand is down"));
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/stalls", 1);
    let out = runner.stop();
    let paths: Vec<_> = api.requests().into_iter().map(|req| req.path).collect();
    assert_eq!(&paths[..4], [DEMAND, "/health", "/v1/copies", DEMAND]);
    assert!(
        text(&out)
            .1
            .contains("demand: the API failed: store: demand is down")
    );
}

#[test]
fn an_unreadable_settings_file_blocks_starts_until_it_is_repaired() {
    let rig = Rig::new();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings("[harnesses\n");
    let mut api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    api.copy_age = None;
    let api = api.serve();
    let runner = rig.run(&api, "2");
    calls(&api, "/v1/copies", 1);
    assert!(requests(&api, "/starts").is_empty());
    rig.settings(&settings);
    calls(&api, "/asks", 1);
    let out = runner.stop();
    assert!(text(&out).1.contains("settings: settings.toml"));
    assert_eq!(requests(&api, "/starts").len(), 1);
}

#[test]
fn an_overlong_pass_is_followed_promptly_by_a_whole_new_pass() {
    let rig = Rig::new();
    let mut api = rig.basic(Vec::new());
    api.copy_age = None;
    let (release, held) = mpsc::channel();
    let (next, began) = mpsc::channel();
    let demands = AtomicUsize::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            match demands.fetch_add(1, Ordering::SeqCst) {
                0 => held.recv_timeout(WAIT).unwrap(),
                1 => next.send(Instant::now()).unwrap(),
                _ => {}
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "2");
    calls(&api, DEMAND, 1);
    thread::sleep(Duration::from_millis(2200));
    let released = Instant::now();
    release.send(()).unwrap();
    let second = began.recv_timeout(WAIT).unwrap();
    runner.stop();
    assert!(second.duration_since(released) < Duration::from_millis(1500));
    let paths: Vec<_> = api
        .requests()
        .into_iter()
        .map(|req| req.path.split('?').next().unwrap().to_owned())
        .collect();
    assert_eq!(
        &paths[..5],
        [DEMAND, EVENTS, "/health", "/v1/copies", DEMAND]
    );
}

#[test]
fn interrupt_in_the_wait_exits_without_another_pass() {
    let rig = Rig::new();
    let api = rig.basic(Vec::new()).serve();
    let runner = rig.run(&api, "2");
    calls(&api, "/health", 1);
    thread::sleep(Duration::from_millis(100));
    let began = Instant::now();
    runner.stop();
    assert!(began.elapsed() < Duration::from_secs(1));
    assert_eq!(requests(&api, DEMAND).len(), 1);
}

#[test]
fn interrupt_during_demand_exits_at_the_next_duty_boundary() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let (release, held) = mpsc::channel();
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            held.recv_timeout(WAIT).unwrap();
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, DEMAND, 1);
    runner.interrupt();
    release.send(()).unwrap();
    runner.finish();
    assert_eq!(api.requests().len(), 1);
}

#[derive(Clone, Copy)]
enum Reply {
    Started,
    WrongLaunch,
    Lost,
    Refused,
    Retry,
}

fn interrupt_pending_start(rig: &Rig, reply: Reply) -> (StandIn, Output) {
    interrupt_pending_start_with(rig, reply, |api| rig.cmd(api), || {})
}

fn interrupt_pending_start_with(
    rig: &Rig,
    reply: Reply,
    command: impl FnOnce(&StandIn) -> Command,
    invalidate: impl FnOnce(),
) -> (StandIn, Output) {
    let api = rig.basic(vec![lane("build", &["card-1", "card-2"], 2, 0)]);
    let recorded = rig.path("recorded-start");
    let (release, held) = mpsc::channel();
    let tries = AtomicUsize::new(0);
    let api = StandIn::start_until(move |req, _| {
        if req.path.ends_with("/starts") && tries.fetch_add(1, Ordering::SeqCst) == 0 {
            held.recv_timeout(WAIT).unwrap();
            match reply {
                Reply::Lost => {
                    // Record the write, then lose the reply and drop the listener.
                    let body = req.json();
                    fs::write(&recorded, body["launch"].as_str().unwrap()).unwrap();
                    return None;
                }
                Reply::Refused => {
                    return Some((409, problem("nothing_claimable", "final refusal")));
                }
                Reply::Retry => return Some((503, problem("store", "try again"))),
                Reply::WrongLaunch => {
                    return Some((200, json!({"lane": "build", "launch": "other"}).to_string()));
                }
                Reply::Started => {}
            }
        }
        Some(api.answer(req))
    });
    let runner = rig.run_with(command(&api), "60");
    calls(&api, "/starts", 1);
    assert!(!rig.path("trees/build").is_dir());
    runner.interrupt();
    invalidate();
    release.send(()).unwrap();
    let out = runner.finish();
    assert_eq!(requests(&api, DEMAND).len(), 1);
    assert!(requests(&api, "/health").is_empty());
    (api, out)
}

#[test]
fn interrupt_drains_the_started_reply_and_forks_only_the_confirmed_worker() {
    let rig = Rig::new();
    let (api, out) = interrupt_pending_start(&rig, Reply::Started);
    let claims = calls(&api, "/claims", 1);
    calls(&api, "/asks", 1);
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert_eq!(claims.len(), 1);
    assert_eq!(text(&out).0.lines().count(), 1);
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
}

#[test]
fn interrupt_drains_retries_after_a_503_problem_for_the_same_launch() {
    let rig = Rig::new();
    let (api, out) = interrupt_pending_start(&rig, Reply::Retry);
    let starts = requests(&api, "/starts");
    let claims = calls(&api, "/claims", 1);
    calls(&api, "/asks", 1);
    assert_eq!(starts.len(), 2);
    assert_eq!(starts[0].json(), starts[1].json());
    assert_eq!(starts[0].json()["launch"], claims[0].json()["launch"]);
    assert_eq!(claims.len(), 1);
    assert!(text(&out).1.contains("the API failed: store: try again"));
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
}

#[test]
fn interrupt_logs_an_unanswered_launch_after_retrying_until_patience_runs_out() {
    let rig = Rig::new();
    let (api, out) = interrupt_pending_start(&rig, Reply::Lost);
    let starts = requests(&api, "/starts");
    let launch = starts[0].json()["launch"].as_str().unwrap().to_owned();
    let (stdout, stderr) = text(&out);
    assert_eq!(starts.len(), 1);
    assert_eq!(
        fs::read_to_string(rig.path("recorded-start")).unwrap(),
        launch
    );
    assert!(requests(&api, "/claims").is_empty());
    assert!(stdout.is_empty() && !rig.path("trees").exists());
    assert!(stderr.contains("sending again in 1s"), "{stderr}");
    assert!(
        stderr
            .lines()
            .any(|line| line.contains(&launch) && line.contains("the API did not answer")),
        "{stderr}"
    );
}

#[test]
fn interrupt_logs_a_final_refusal_and_spawns_no_worker() {
    let rig = Rig::new();
    let (api, out) = interrupt_pending_start(&rig, Reply::Refused);
    let starts = requests(&api, "/starts");
    let launch = starts[0].json()["launch"].as_str().unwrap().to_owned();
    let (stdout, stderr) = text(&out);
    assert_eq!(starts.len(), 1);
    assert!(requests(&api, "/claims").is_empty());
    assert!(stdout.is_empty() && !rig.path("trees").exists());
    assert!(
        stderr.lines().any(|line| line.contains(&launch)
            && line.contains("refused nothing_claimable: final refusal")),
        "{stderr}"
    );
}

#[test]
fn interrupt_rejects_a_started_reply_for_another_launch() {
    let rig = Rig::new();
    let (api, out) = interrupt_pending_start(&rig, Reply::WrongLaunch);
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    let body = starts[0].json();
    let launch = body["launch"].as_str().unwrap();
    let (stdout, stderr) = text(&out);
    assert!(requests(&api, "/claims").is_empty());
    assert!(stdout.is_empty() && !rig.path("trees").exists());
    assert!(stderr.contains(&format!(
        "confirmed launch other on lane build, expected {launch}"
    )));
}

#[test]
fn interrupt_logs_the_confirmed_launch_if_worktree_creation_fails() {
    let rig = Rig::new();
    fs::write(rig.path("trees"), b"blocks worktree creation").unwrap();
    let (api, out) = interrupt_pending_start(&rig, Reply::Started);
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    assert!(requests(&api, "/claims").is_empty());
    let launch = starts[0].json()["launch"].as_str().unwrap().to_owned();
    let (stdout, stderr) = text(&out);
    assert!(stdout.is_empty());
    assert!(
        stderr
            .lines()
            .any(|line| line.contains(&launch) && line.contains("trees/build")),
        "{stderr}"
    );
}

#[test]
fn interrupt_logs_the_confirmed_launch_if_cm_work_cannot_spawn() {
    let rig = Rig::new();
    let exe = rig.path("runner");
    copy_executable(Path::new(env!("CARGO_BIN_EXE_cm")), &exe);
    let (api, out) = interrupt_pending_start_with(
        &rig,
        Reply::Started,
        |api| rig.command(api, &exe),
        || fs::remove_file(&exe).unwrap(),
    );
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    assert!(requests(&api, "/claims").is_empty());
    let launch = starts[0].json()["launch"].as_str().unwrap().to_owned();
    let (stdout, stderr) = text(&out);
    assert!(stdout.is_empty());
    assert!(
        stderr
            .lines()
            .any(|line| line.contains(&launch) && line.contains("cm work:")),
        "{stderr}"
    );
    assert!(rig.path(&format!("trees/build/{launch}")).is_dir());
}

#[test]
fn a_running_cm_work_survives_an_interrupt_to_the_loop_group() {
    let rig = Rig::new();
    fs::write(rig.path("home/hold-worker"), b"").unwrap();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    let claims = calls(&api, "/claims", 1);
    let launch = claims[0].json()["launch"].as_str().unwrap().to_owned();
    let ready = rig.path(&format!("trees/build/{launch}/worker-ready"));
    until(|| ready.exists().then_some(()));
    runner.stop();
    assert!(requests(&api, "/asks").is_empty());
    fs::write(rig.path("home/let-worker-finish"), b"").unwrap();
    calls(&api, "/asks", 1);
    assert_eq!(requests(&api, "/starts").len(), 1);
}

#[test]
fn the_parser_requires_one_mode_and_the_help_lists_the_loop_flags() {
    let rig = Rig::new();
    let api = rig.basic(Vec::new()).serve();
    let loop_flags = [
        "--loop",
        "--every",
        "1",
        "--key",
        "tokens/signing.pem",
        "--lanes",
        "lanes.toml",
        "--settings",
        "settings.toml",
    ];
    for (flags, why) in [
        (
            [loop_flags.as_slice(), &["--checkout", "work"]].concat(),
            "--checkout",
        ),
        (
            [loop_flags.as_slice(), &["--no-ship"]].concat(),
            "--no-ship",
        ),
        (
            [&["--loop", "--every", "0"], &loop_flags[3..]].concat(),
            "0 is not in",
        ),
        ([loop_flags.as_slice(), &["--once"]].concat(), "--once"),
        (vec![], "--once"),
        (vec!["--loop"], "--every"),
    ] {
        let out = rig.cmd(&api).args(flags).output().unwrap();
        let stderr = text(&out).1;
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(why), "{stderr}");
    }
    let out = rig.cmd(&api).args(["--loop", "--help"]).output().unwrap();
    assert!(out.status.success());
    let help = text(&out).0;
    for flag in [
        "--loop",
        "--once",
        "--every",
        "--key",
        "--lanes",
        "--settings",
        "--checkout",
        "--no-ship",
        "--epoch",
        "--json",
        "--help",
    ] {
        assert!(help.contains(flag), "{flag}: {help}");
    }
    assert!(api.requests().is_empty());
}
