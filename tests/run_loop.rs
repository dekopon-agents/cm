//! Run the actual loop and its workers with a local Git origin and a stand-in API.

#![allow(clippy::disallowed_methods)]

mod common;
#[path = "run_loop/gauges.rs"]
mod gauges;
#[path = "run_loop/recovery.rs"]
mod recovery;
#[path = "run_loop/repositories.rs"]
mod repositories;
#[path = "run_loop/reviews.rs"]
mod reviews;
#[path = "run_loop/setup.rs"]
mod setup;
#[path = "run_loop/trace.rs"]
mod trace;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::*;
use serde_json::{Value, json};

const DEMAND: &str = "/v1/epochs/demo/demand";
const EVENTS: &str = "/v1/epochs/demo/events";
const WAIT: Duration = Duration::from_secs(30);
const CODEXBAR: &str = r#"
if read -r unused; then
    echo 'codexbar received stdin' >&2
    exit 1
fi
printf '%s | %s\n' "$*" "${CLAUDE_CONFIG_DIR:-none}" >> "$HOME/gauge-calls"
case "$3" in
    codex) account=codex ;;
    claude) account="claude:${CLAUDE_CONFIG_DIR##*/.claude-}" ;;
    *) exit 2 ;;
esac
if [ -f "$HOME/gauge-$account.json" ]; then
    cat "$HOME/gauge-$account.json"
else
    printf '[{"usage":{"secondary":{"usedPercent":0}}}]\n'
fi
"#;
const HARNESS: &str = r#"
cat > packet-seen
if [ "${GIT_DIR+x}${GIT_WORK_TREE+x}${GIT_INDEX_FILE+x}" ]; then
    echo 'inherited Git variables' >&2
    exit 1
fi
printf 'kit=%s %s profile=%s\n' "$1" "$2" "${CLAUDE_CONFIG_DIR:-none}"
printf 'stderr from harness\n' >&2
if [ -f "$HOME/hold-worker" ]; then
    touch worker-ready
    i=0
    while [ ! -f "$HOME/let-worker-finish" ] && [ "$i" -lt 600 ]; do
        sleep .05
        i=$((i + 1))
    done
fi
printf '{"ask":"test worker finished"}' > .cm/result.json
"#;

struct Rig {
    dir: tempfile::TempDir,
    key: PathBuf,
    now: u64,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        repository(dir.path(), &[("source", "from the origin\n")]);
        let rig = Self {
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
        tool(&rig.path("bin"), "codexbar", CODEXBAR);
        rig.configure(&[("build", "codex-exec", "model-a", "high")]);
        rig
    }

    fn path(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    fn configure(&self, lanes: &[(&str, &str, &str, &str)]) {
        self.lane_table(lanes, &[]);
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

    fn lane_table(&self, lanes: &[(&str, &str, &str, &str)], adopting: &[&str]) {
        let mut text = "[files]\n\"template/worker\" = \"recipes/worker.md\"\n".to_owned();
        for (lane, harness, model, effort) in lanes {
            let adopts = adopting.contains(lane);
            text.push_str(&format!(
                r#"
[[lanes]]
worker = "model"
kit = {{ harness = "{harness}", model = "{model}", effort = "{effort}", recipe = {{ template = "worker", rules = [], skills = [] }} }}
limits = {{ capacity = 10, lease = 3600, attempts = 3 }}
lane = {{ name = "{lane}", asks = 2, preflight = false, after = [], adopts = {adopts} }}
"#
            ));
        }
        fs::write(self.path("lanes.toml"), text).unwrap();
    }

    fn lane_settings(&self, lane: &str, extra: &str) -> String {
        self.lane_origin(lane, &self.path("origin.git"), extra)
    }

    fn lane_origin(&self, lane: &str, origin: &Path, extra: &str) -> String {
        format!(
            "\n[lanes.{lane}]\norigin = {origin:?}\nworktrees = \"trees/{lane}\"\nlogs = \"logs/{lane}\"\n{extra}\n",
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
        common::telemetry::isolate(&mut command);
        command
            .current_dir(self.dir.path())
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", "tokens")
            .env("CM_PATIENCE_SECONDS", "3")
            .env("HOME", self.path("home"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("CODEX_HOME", self.path("codex"))
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .args(["--epoch", "demo"]);
        command
    }

    fn run(&self, api: &StandIn, every: &str) -> Runner {
        self.run_with(self.cmd(api), every)
    }

    fn git_wrapper(&self, api: &StandIn, script: &str) -> Command {
        let real = Command::new("which").arg("git").output().unwrap();
        assert!(real.status.success());
        let real = std::str::from_utf8(&real.stdout).unwrap().trim();
        tool(
            &self.path("bin"),
            "git",
            &format!("{script}\nexec \"$CM_TEST_REAL_GIT\" \"$@\""),
        );
        let mut command = self.cmd(api);
        command.env("CM_TEST_REAL_GIT", real);
        command
    }

    fn run_with(&self, mut command: Command, every: &str) -> Runner {
        let child = command
            .args(["run", "--loop", "--every", every, "--key"])
            .arg(&self.key)
            .args(["--lanes", "lanes.toml", "--settings", "settings.toml"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        Runner(Some(child))
    }

    fn basic(&self, lanes: Vec<Value>) -> Api {
        let base = sh(&self.path("origin.git"), &["rev-parse", "refs/heads/main"]);
        Api {
            demand: json!({ "lanes": lanes }),
            events: vec![json!({"seq": 1, "at": self.now, "actor": "t", "verb": "create"})],
            base,
            copy_age: Some(0),
            starts: RefCell::default(),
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
            "from the origin\n"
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
            tree.canonicalize().unwrap().join(".git").to_str().unwrap(),
        );
        assert!(!tree.join(".git/objects/info/alternates").exists());
        let origin = self.path("origin.git");
        for args in [
            &["remote", "get-url", "origin"][..],
            &["remote", "get-url", "--push", "origin"],
        ] {
            assert_eq!(sh(&tree, args), origin.to_str().unwrap());
        }
    }
}

fn default_harnesses() -> String {
    r#"
[harnesses]
codex-exec = ["harness", "{model}", "{effort}"]
claude-print = ["harness", "{model}", "{effort}"]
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

    fn output(mut self) -> Output {
        let child = self.0.as_mut().unwrap();
        until(|| child.try_wait().unwrap().is_some().then_some(()));
        self.0.take().unwrap().wait_with_output().unwrap()
    }

    fn finish(self) -> Output {
        let out = self.output();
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

const PASS_LINE: &str = "cm run: pass at ";

fn pass_time(line: &str) -> u64 {
    let timestamp = line.strip_prefix(PASS_LINE).expect(line);
    assert!(timestamp.ends_with('Z'), "{line}");
    time::OffsetDateTime::parse(timestamp, &time::format_description::well_known::Rfc3339)
        .unwrap()
        .unix_timestamp()
        .try_into()
        .unwrap()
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
    starts: RefCell<BTreeMap<String, BTreeSet<String>>>,
}

impl Api {
    fn serve(self) -> StandIn {
        StandIn::start(move |req, _| self.answer(req))
    }

    fn answer(&self, req: &Request) -> (u16, String) {
        let path = req.path.split('?').next().unwrap();
        let lane = path.split('/').nth(5).unwrap_or_default();
        let body = match path {
            DEMAND => {
                let mut demand = self.demand.clone();
                let starts = self.starts.borrow();
                for lane in demand["lanes"].as_array_mut().unwrap() {
                    if let Some(launches) = starts.get(lane["lane"].as_str().unwrap()) {
                        let pending = lane["starts_pending"].as_u64().unwrap() as usize;
                        let cards = lane["claimable"].as_array_mut().unwrap();
                        let first = pending.min(cards.len());
                        let end = (first + launches.len()).min(cards.len());
                        cards.drain(first..end);
                    }
                }
                demand
            }
            EVENTS => json!({"lineage": "l-1", "page": "all", "entries": self.events}),
            "/health" => {
                let mut health: Value = serde_json::from_str(HEALTH).unwrap();
                if let Some(age) = self.copy_age {
                    health["copy_age"] = json!(age);
                }
                health
            }
            "/v1/copies" => json!({"copy": "copy-1", "at": 1}),
            p if p.ends_with("/starts") => {
                let body = req.json();
                let launch = body["launch"].as_str().unwrap();
                self.starts
                    .borrow_mut()
                    .entry(lane.to_owned())
                    .or_default()
                    .insert(launch.to_owned());
                json!({"lane": lane, "launch": launch})
            }
            p if p.ends_with("/claims") => claimed(req, &self.base),
            p if p.ends_with("/asks") => {
                let claim = p.split('/').nth(5).unwrap();
                let card = claim.strip_prefix("claim-").unwrap();
                json!({"repeated": false, "receipt": {"kind": "asked", "card": card, "bug": "bug-1"}, "opened": []})
            }
            p if p.ends_with("/release") => {
                let claim = p.split('/').nth(5).unwrap();
                let card = claim.strip_prefix("claim-").unwrap();
                json!({"repeated": false, "receipt": {"kind": "released", "card": card}, "opened": []})
            }
            p if p.ends_with("/result") => {
                let claim = p.split('/').nth(5).unwrap();
                let card = claim.strip_prefix("claim-").unwrap();
                json!({"repeated": false, "receipt": {"kind": "submitted", "card": card, "submission": 1}, "opened": []})
            }
            p if p.ends_with("/faults") || p.ends_with("/stalls") => {
                json!({"repeated": false, "receipt": {"kind": "filed", "bug": "bug-1"}, "opened": []})
            }
            _ => return (404, problem("no_path", "no such route")),
        };
        (200, body.to_string())
    }
}

fn claimed(req: &Request, base: &str) -> Value {
    let body = req.json();
    let card = body["card"].as_str().unwrap();
    assert_eq!(body["base"], base);
    json!({"kind": "claimed", "repeated": false, "claim": format!("claim-{card}"),
        "card": card, "card_kind": "work", "generation": 1,
        "lease_until": 4_000_000_000u64, "packet": "Do the work.\n", "pins": [],
        "target": {"repository": "o/r", "branch": format!("card/demo/{card}"),
            "base": {"from": "client", "commit": base}}})
}

fn create(dir: &Path) {
    fs::create_dir_all(dir).unwrap();
}

#[test]
fn a_counted_card_runs_cm_work_in_its_own_clone_with_the_lane_kit() {
    let rig = Rig::new();
    let origin = rig.path("origin.git");
    sh(&origin, &["config", "cm.fixture", "origin-only"]);
    let blob = sh(&origin, &["rev-parse", "main:source"]);
    let (prefix, suffix) = blob.split_at(2);
    let object = origin.join("objects").join(prefix).join(suffix);
    assert_eq!(fs::metadata(&object).unwrap().nlink(), 1);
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
            let clone = trees.join(launch);
            assert!(clone.join(".git").is_dir());
            assert_eq!(sh(&clone, &["branch", "--show-current"]), "main");
            let status = Command::new("git")
                .current_dir(clone)
                .args(["config", "--local", "--get", "cm.fixture"])
                .stdout(Stdio::null())
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(1), "no config copied from origin");
        }
        api.answer(req)
    });
    let mut command = rig.cmd(&api);
    for key in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        command.env(key, rig.path("wrong-repo"));
    }
    let runner = rig.run_with(command, "60");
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
    assert_eq!(fs::metadata(object).unwrap().nlink(), 1);
    let launch = started[0].json()["launch"].as_str().unwrap().to_owned();
    let log = fs::read_to_string(rig.path(&format!("logs/build/{launch}.log"))).unwrap();
    assert!(log.starts_with("earlier output\n"), "{log}");
    let stdout = text(&out).0;
    let (fields, path) = stdout.trim().split_once(" clone=").unwrap();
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

#[test]
fn the_loop_launches_direct_workers_and_leaves_the_grant_to_cm_work() {
    for granted in [true, false] {
        let rig = Rig::new();
        let mut files = vec![("source", "from the adopting origin\n")];
        if granted {
            files.push(DIRECT_GRANT);
        }
        let work = repository(&rig.path("direct"), &files);
        let direct_base = sh(&work, &["rev-parse", "HEAD"]);
        let direct_origin = rig.path("direct/origin.git");
        let ordinary_origin = rig.path("origin.git");
        let profile = rig.path("home/.claude-account");
        create(&profile);
        token(&rig.path("tokens"), "demo", "work", Some("adopting"));
        rig.lane_table(
            &[
                ("adopting", "claude-print", "model-b", "low"),
                ("build", "codex-exec", "model-a", "high"),
            ],
            &["adopting"],
        );
        rig.settings(
            &[
                default_harnesses(),
                rig.lane_origin("adopting", &direct_origin, r#"profile = "account""#),
                rig.lane_settings("build", ""),
            ]
            .concat(),
        );
        let api = rig.basic(vec![
            lane("adopting", &["card-1"], 1, 0),
            lane("build", &["card-2"], 1, 0),
        ]);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/adopting/claims") {
                (200, claimed(req, &direct_base).to_string())
            } else {
                api.answer(req)
            }
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/claim-card-2/asks", 1);
        let out = runner.stop();
        let (stdout, stderr) = text(&out);
        let lines: Vec<_> = stderr.lines().collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        pass_time(lines[0]);
        let starts = requests(&api, "/starts");
        assert_eq!(starts.len(), 2);
        let direct_report = if granted { "asks" } else { "release" };
        calls(&api, &format!("/claim-card-1/{direct_report}"), 1);
        let claims = requests(&api, "/claims");
        assert_eq!(claims.len(), 2);
        let expected = [
            ("adopting", "card-1", "account", direct_origin, true),
            ("build", "card-2", "-", ordinary_origin, false),
        ];
        let mut lines = stdout.lines();
        for ((lane, card, profile_name, origin, direct), start) in expected.into_iter().zip(starts)
        {
            assert!(start.path.ends_with(&format!("/{lane}/starts")));
            let started = start.json();
            let launch = started["launch"].as_str().unwrap();
            let claim = claims
                .iter()
                .find(|req| req.path.ends_with(&format!("/{lane}/claims")))
                .unwrap()
                .json();
            assert_eq!(claim["launch"], launch);
            assert_eq!(claim["card"], card);
            let clone = rig.path(&format!("trees/{lane}/{launch}"));
            let (fields, path) = lines.next().unwrap().split_once(" clone=").unwrap();
            assert_eq!(
                fields,
                format!("lane={lane} launch={launch} card={card} profile={profile_name}")
            );
            assert_eq!(
                Path::new(path).canonicalize().unwrap(),
                clone.canonicalize().unwrap()
            );
            assert!(clone.join(".git").is_dir());
            assert!(!clone.join(".git/objects/info/alternates").exists());
            assert_eq!(
                sh(&clone, &["remote", "get-url", "origin"]),
                origin.to_str().unwrap()
            );
            if direct && !granted {
                assert!(!clone.join(".cm/claim.json").exists());
                assert!(!clone.join("packet-seen").exists());
            } else {
                let held: Value =
                    serde_json::from_slice(&fs::read(clone.join(".cm/claim.json")).unwrap())
                        .unwrap();
                assert_eq!(held["direct"], direct);
                if direct {
                    let log =
                        fs::read_to_string(rig.path(&format!("logs/{lane}/{launch}.log"))).unwrap();
                    assert!(
                        log.contains(&format!("kit=model-b low profile={}", profile.display())),
                        "{log}"
                    );
                }
            }
        }
        assert!(lines.next().is_none(), "{stdout}");
        if !granted {
            let releases = requests(&api, "/release");
            assert_eq!(releases.len(), 1);
            assert!(
                releases[0].json()["reason"]
                    .as_str()
                    .unwrap()
                    .contains("no file .cm-direct.toml")
            );
        }
    }
}

#[test]
fn interrupt_during_clone_does_not_kill_a_confirmed_start() {
    let rig = Rig::new();
    let api = rig
        .basic(vec![lane("build", &["card-1", "card-2"], 2, 0)])
        .serve();
    let command = rig.git_wrapper(
        &api,
        r#"
for arg; do
    if [ "$arg" = clone ]; then
        touch "$HOME/local-setup"
        i=0
        while [ ! -f "$HOME/finish-local-setup" ] && [ "$i" -lt 600 ]; do
            sleep .05
            i=$((i + 1))
        done
        break
    fi
done
"#,
    );
    let runner = rig.run_with(command, "60");
    until(|| rig.path("home/local-setup").exists().then_some(()));
    runner.interrupt();
    fs::write(rig.path("home/finish-local-setup"), "").unwrap();
    runner.finish();
    calls(&api, "/asks", 1);
    let claims = requests(&api, "/claims");
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert_eq!(claims.len(), 1);
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
}

#[test]
fn a_released_work_card_submits_both_changes_from_a_new_clone() {
    for ending in [
        FirstAttempt::Release,
        FirstAttempt::Unpublished,
        FirstAttempt::LostReleaseReply,
    ] {
        retry_work_card(ending);
    }
}

#[test]
fn a_work_retry_without_its_previous_clone_starts_at_origin() {
    retry_work_card(FirstAttempt::Removed);
}

#[test]
fn a_cut_work_card_retries_after_a_loop_restart_in_its_own_clone() {
    for ending in [FirstAttempt::LeaseCut, FirstAttempt::StillRunning] {
        retry_work_card(ending);
    }
}

#[test]
fn a_retry_refuses_divergent_origin_without_losing_either_attempts_work() {
    retry_work_card(FirstAttempt::DivergentOrigin);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FirstAttempt {
    Release,
    Unpublished,
    LostReleaseReply,
    Removed,
    LeaseCut,
    StillRunning,
    DivergentOrigin,
}

fn retry_work_card(ending: FirstAttempt) {
    let rig = Rig::new();
    let branch = "card/demo/card-1";
    let lose_reply = ending == FirstAttempt::LostReleaseReply;
    let remove_previous = ending == FirstAttempt::Removed;
    let restart = matches!(ending, FirstAttempt::LeaseCut | FirstAttempt::StillRunning);
    let publish = match ending {
        FirstAttempt::Unpublished => String::new(),
        _ => format!(
            r#"
git push -q origin HEAD:refs/heads/{branch}
git rev-parse HEAD > "$HOME/published"
"#
        ),
    };
    tool(
        &rig.path("bin"),
        "gh",
        r#"
case "$1 $2" in
"pr list") echo '[]' ;;
"pr create") echo https://forge.example.invalid/o/r/pull/1 ;;
"pr view") printf '{"url":"%s","headRefOid":"%s","isCrossRepository":false,"state":"OPEN"}\n' "$3" "$(git rev-parse HEAD)" ;;
*) exit 1 ;;
esac
"#,
    );
    let expect = if remove_previous {
        r#"
test "$(cat published-change)" = published
test ! -e private-commit
test ! -e "new file"
test ! -e binary
test -e source
"#
    } else {
        r#"
test "$(cat published-change)" = "first attempt edit"
test "$(cat private-commit)" = private
test -L "new file"
test -f binary
test ! -e source
"#
    };
    let first_end = match ending {
        FirstAttempt::LeaseCut => "touch \"$HOME/first-ready\"; sleep 30",
        FirstAttempt::StillRunning => {
            r#"
touch "$HOME/first-ready"
wait_for "$HOME/retry-head"
echo 'old worker kept writing' > published-change
touch "$HOME/old-wrote"
"#
        }
        _ => "",
    };
    let after_retry = if ending == FirstAttempt::StillRunning {
        r#"
wait_for "$HOME/old-wrote"
test "$(cat published-change)" = 'first attempt edit'
"#
    } else {
        ""
    };
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
set -eu
test "$(git branch --show-current)" = {branch}
wait_for() {{
    i=0
    while [ ! -f "$1" ] && [ "$i" -lt 300 ]; do
        sleep .05
        i=$((i + 1))
    done
    test -f "$1"
}}
if mkdir "$HOME/first-attempt" 2>/dev/null; then
    echo published > published-change
    echo private > private-commit
    record() {{
        git add "$1"
        git commit -qm "$2"
    }}
    record published-change 'Publish the card branch'
    {publish}
    record private-commit 'Keep earlier work'
    git rev-parse HEAD > "$HOME/first-head"
    printf 'first attempt edit\n' > published-change
    git rm -q source
    ln -s private-commit "new file"
    printf '\000\377\n' > binary
    echo /ignored >> .git/info/exclude
    touch ignored
    {first_end}
    exit 1
fi
{expect}
test ! -e ignored
test -z "$(git status --porcelain)"
git rev-parse HEAD > "$HOME/retry-head"
{after_retry}
echo finished > finish
printf '{{"summary":"Finish the work"}}' > .cm/result.json
"#
        ),
    );
    let trees = rig.path("trees/build");
    let restarted = rig.path("home/restarted");
    let work = rig.path("work");
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let releases = Cell::new(0);
    let second_finished = Cell::new(false);
    let (acked, release_ack) = mpsc::channel();
    let api = StandIn::start_with(move |req, _| {
        let starts = api.starts.borrow().get("build").map_or(0, BTreeSet::len);
        let released = releases.get() >= if lose_reply { 2 } else { 1 };
        let can_retry = match ending {
            FirstAttempt::LeaseCut => restarted.exists() && released,
            // The stand-in cuts the claim before its worker has stopped writing.
            FirstAttempt::StillRunning => restarted.exists(),
            _ => released,
        };
        if req.path == DEMAND && starts == 1 && can_retry {
            // A release has made the card claimable even if its response never arrived.
            return Reply::Answer(200, api.demand.to_string());
        }
        if req.path == DEMAND
            && ending == FirstAttempt::DivergentOrigin
            && starts == 2
            && second_finished.get()
        {
            return Reply::Answer(200, api.demand.to_string());
        }
        if req.path.ends_with("/claim-card-1/release") {
            let count = releases.get() + 1;
            releases.set(count);
            if remove_previous {
                let started = api.starts.borrow();
                fs::remove_dir_all(trees.join(started["build"].first().unwrap())).unwrap();
            }
            if ending == FirstAttempt::DivergentOrigin {
                sh(&work, &["fetch", "-q", "origin", branch]);
                sh(&work, &["checkout", "-q", "--detach", "FETCH_HEAD"]);
                fs::write(work.join("remote-work"), "from another checkout\n").unwrap();
                sh(&work, &["add", "remote-work"]);
                sh(&work, &["commit", "-qm", "Advance the published branch"]);
                sh(
                    &work,
                    &["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")],
                );
            }
            if lose_reply && !second_finished.get() {
                return Reply::Disconnect;
            }
            acked.send(()).unwrap();
            let (status, body) = api.answer(req);
            let mut body: Value = serde_json::from_str(&body).unwrap();
            body["repeated"] = json!(count > 1);
            return Reply::Answer(status, body.to_string());
        }
        if req.path.ends_with("/claims") {
            let (_, body) = api.answer(req);
            let mut claim: Value = serde_json::from_str(&body).unwrap();
            if starts == 3 {
                claim["claim"] = json!("third-claim");
                claim["generation"] = json!(3);
            } else if starts == 2 {
                claim["claim"] = json!("second-claim");
                claim["generation"] = json!(2);
            } else if ending == FirstAttempt::LeaseCut {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs();
                claim["lease_until"] = json!(now + 606);
            }
            return Reply::Answer(200, claim.to_string());
        }
        if req.path.ends_with("/second-claim/result")
            || req.path.ends_with("/second-claim/release")
            || req.path.ends_with("/third-claim/release")
        {
            second_finished.set(true);
            let (kind, receipt) = if req.path.ends_with("/result") {
                ("submitted", json!({"submission": 1}))
            } else {
                ("released", json!({}))
            };
            let mut receipt = receipt;
            receipt["kind"] = json!(kind);
            receipt["card"] = json!("card-1");
            return Reply::Answer(
                200,
                json!({"repeated": false, "receipt": receipt, "opened": []}).to_string(),
            );
        }
        api.answer(req).into()
    });
    let run = || {
        let mut command = rig.cmd(&api);
        command
            .env("CM_PATIENCE_SECONDS", "45")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid");
        rig.run_with(command, "1")
    };
    let runner = run();
    let runner = if restart {
        until(|| rig.path("home/first-ready").exists().then_some(()));
        runner.stop();
        fs::write(rig.path("home/restarted"), "").unwrap();
        run()
    } else {
        runner
    };
    let result = until(|| {
        requests(&api, "/second-claim/result")
            .into_iter()
            .chain(requests(&api, "/second-claim/release"))
            .next()
    });
    let third = (ending == FirstAttempt::DivergentOrigin)
        .then(|| calls(&api, "/third-claim/release", 1).remove(0));
    runner.stop();
    release_ack.recv_timeout(WAIT).unwrap();

    let attempts = if third.is_some() { 3 } else { 2 };
    assert_eq!(requests(&api, "/starts").len(), attempts);
    let releases = requests(&api, "/claim-card-1/release");
    if lose_reply {
        assert!(releases.len() >= 3);
    } else {
        assert_eq!(releases.len(), 1);
    }
    let cause = if ending == FirstAttempt::LeaseCut {
        "ten minutes"
    } else {
        "command failed"
    };
    assert!(
        releases[0].json()["reason"]
            .as_str()
            .unwrap()
            .contains(cause)
    );
    assert!(releases[0].json().get("setup").is_none());
    assert!(
        releases
            .iter()
            .all(|request| request.body == releases[0].body)
    );
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), attempts);
    let tree = |claim: &Request| {
        rig.path("trees/build")
            .join(claim.json()["launch"].as_str().unwrap())
    };
    let old = tree(&claims[0]);
    let new = tree(&claims[1]);
    assert_ne!(old, new);
    if let Some(third) = third {
        assert!(result.path.ends_with("/release"));
        for report in [result, third] {
            assert!(
                report.json()["reason"]
                    .as_str()
                    .unwrap()
                    .contains("fast-forward"),
                "{}",
                report.json()
            );
        }
        assert!(!rig.path("home/retry-head").exists());
        assert_eq!(sh(&old, &["show", "HEAD:private-commit"]), "private");
        let third = tree(&claims[2]);
        assert_ne!(third, old);
        assert_ne!(third, new);
        for clone in [&new, &third] {
            assert_eq!(
                sh(clone, &["show", "HEAD:published-change"]),
                "first attempt edit"
            );
            assert!(!clone.join(".cm/claim.json").exists());
        }
        assert_eq!(
            sh(
                &rig.path("origin.git"),
                &["show", &format!("{branch}:remote-work")]
            ),
            "from another checkout"
        );
        return;
    }
    assert!(
        result.path.ends_with("/result"),
        "retry released: {}",
        result.json()
    );
    let submitted = result.json();
    let head = submitted["revision"]["head"].as_str().unwrap();
    assert_eq!(sh(&new, &["branch", "--show-current"]), branch);
    assert_eq!(
        sh(&new, &["remote", "get-url", "origin"]),
        rig.path("origin.git").to_str().unwrap()
    );
    assert!(!new.join(".git/objects/info/alternates").exists());
    assert_eq!(sh(&new, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        sh(
            &rig.path("origin.git"),
            &["rev-parse", &format!("refs/heads/{branch}")]
        ),
        head
    );
    let retry_head = fs::read_to_string(rig.path("home/retry-head")).unwrap();
    assert_eq!(sh(&new, &["rev-parse", "HEAD^"]), retry_head.trim());
    if remove_previous {
        assert!(!old.exists());
        assert_eq!(
            retry_head,
            fs::read_to_string(rig.path("home/published")).unwrap()
        );
        assert_eq!(sh(&new, &["show", "HEAD:published-change"]), "published");
    } else {
        let first_head = fs::read_to_string(rig.path("home/first-head")).unwrap();
        assert_eq!(sh(&old, &["rev-parse", "HEAD"]), first_head.trim());
        assert_eq!(sh(&new, &["rev-parse", "HEAD^^"]), first_head.trim());
        assert_eq!(
            sh(&new, &["log", "-1", "--format=%s", "HEAD^"]),
            "An earlier attempt was cut short; its changes, kept"
        );
        assert_eq!(sh(&old, &["show", "HEAD:published-change"]), "published");
        let left = if ending == FirstAttempt::StillRunning {
            "old worker kept writing\n"
        } else {
            "first attempt edit\n"
        };
        assert_eq!(
            fs::read_to_string(old.join("published-change")).unwrap(),
            left
        );
        assert_eq!(
            sh(&new, &["show", "HEAD:published-change"]),
            "first attempt edit"
        );
        assert_eq!(sh(&new, &["show", "HEAD:private-commit"]), "private");
        assert_eq!(sh(&new, &["show", "HEAD:new file"]), "private-commit");
        assert_eq!(fs::read(new.join("binary")).unwrap(), [0, 255, b'\n']);
    }
}

#[test]
fn review_bug_and_direct_work_retries_start_clean() {
    for (kind, direct) in [("review", false), ("bug", false), ("work", true)] {
        let rig = Rig::new();
        if direct {
            commit(&rig.path("work"), &[DIRECT_GRANT], "Allow direct work");
            rig.lane_table(&[("build", "codex-exec", "model-a", "high")], &["build"]);
        }
        let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
        let (answer, route) = if kind == "review" {
            (json!({"verdict": "accept", "findings": []}), "result")
        } else {
            (json!({"ask": "Clean retry"}), "asks")
        };
        let done = format!("/claim-retry/{route}");
        tool(
            &rig.path("bin"),
            "harness",
            &format!(
                r#"
set -eu
test -z "$(git branch --show-current)"
if mkdir "$HOME/first-attempt" 2>/dev/null; then
    echo leftover > source
    touch untracked
    exit 1
fi
test "$(git rev-parse HEAD)" = {}
test "$(cat source)" = "from the origin"
test ! -e untracked
test -z "$(git status --porcelain)"
printf '%s' '{answer}' > .cm/result.json
"#,
                api.base
            ),
        );
        let released = Cell::new(false);
        let api = StandIn::start(move |req, _| {
            let starts = api.starts.borrow().get("build").map_or(0, BTreeSet::len);
            if req.path == DEMAND && starts == 1 && released.get() {
                return (200, api.demand.to_string());
            }
            if req.path.ends_with("/claim-card-1/release") {
                released.set(true);
            }
            if req.path.ends_with("/claim-retry/result") {
                return (
                    200,
                    json!({"repeated": false, "opened": [],
                        "receipt": {"kind": "judged", "card": "card-1", "verdict": "accept"}})
                    .to_string(),
                );
            }
            if req.path.ends_with("/claims") {
                let (_, body) = api.answer(req);
                let mut claim: Value = serde_json::from_str(&body).unwrap();
                claim["card_kind"] = json!(kind);
                claim["generation"] = json!(starts);
                if starts == 2 {
                    claim["claim"] = json!("claim-retry");
                }
                if kind == "review" {
                    claim["judges"] = json!({"kind": "commit", "commit": api.base});
                } else if kind == "bug" {
                    claim.as_object_mut().unwrap().remove("target");
                }
                return (200, claim.to_string());
            }
            api.answer(req)
        });
        let runner = rig.run(&api, "1");
        let result = until(|| {
            requests(&api, &done)
                .into_iter()
                .chain(requests(&api, "/claim-retry/release"))
                .next()
        });
        runner.stop();
        assert!(result.path.ends_with(&done), "{kind}: {}", result.json());
        let claims = requests(&api, "/claims");
        let launch = |index: usize| claims[index].json()["launch"].as_str().unwrap().to_owned();
        assert_ne!(launch(0), launch(1));
        let first = rig.path("trees/build").join(launch(0));
        assert_eq!(
            fs::read_to_string(first.join("source")).unwrap(),
            "leftover\n"
        );
        assert!(first.join("untracked").exists());
    }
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
        lane("pending", &["card-a", "card-b"], 1, 9),
        lane("empty", &[], 0, 0),
        lane("ship", &["ready-to-ship"], 0, 0),
        json!({"lane": "human", "claimable": ["for-a-person"], "starts_pending": 0,
            "starts_unclaimed": 0}),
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
    let out = runner.stop();
    let (stdout, stderr) = text(&out);
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.starts_with("cm run: hold: "))
            .collect::<Vec<_>>(),
        [
            "cm run: hold: full claimable=1 capacity_left=0 starts_pending=0 (capacity or hourly ceiling)",
            "cm run: hold: ceiling claimable=1 capacity_left=8 starts_pending=0 (capacity or hourly ceiling)",
            "cm run: hold: over claimable=1 capacity_left=8 starts_pending=0 (capacity or hourly ceiling)",
            "cm run: hold: pending claimable=2 capacity_left=1 starts_pending=9 (capacity or hourly ceiling)",
        ],
        "{stderr}"
    );
    assert!(!stdout.contains("cm run: hold: "), "{stdout}");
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
fn run_ceiling_is_reread_and_bounds_launches() {
    let rig = Rig::new();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!("{settings}\n[run]\nceiling = 0\n"));
    let mut api = rig.basic(vec![lane("build", &["card-1", "over-hour"], 2, 0)]);
    for seq in 2..31 {
        api.events.push(start_event(seq, "build", rig.now - 60));
    }
    api.events.push(start_event(31, "build", rig.now - 3600));
    let demands = Cell::new(0);
    let (release, held) = mpsc::channel();
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            demands.set(demands.get() + 1);
            if demands.get() > 2 {
                return (200, json!({"lanes": []}).to_string());
            }
        }
        if req.path == EVENTS && demands.get() == 1 {
            return (
                200,
                json!({"lineage": "l-1", "page": "all", "entries": &api.events[..1]}).to_string(),
            );
        }
        if req.path == "/health" && demands.get() == 1 {
            held.recv_timeout(WAIT).unwrap();
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "2");
    calls(&api, "/health", 1);
    assert!(requests(&api, "/starts").is_empty());
    rig.settings(&format!("{settings}\n[run]\nceiling = 30\n"));
    release.send(()).unwrap();
    calls(&api, "/health", 2);
    assert_eq!(requests(&api, "/starts").len(), 1);
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert!(
        stderr.contains(
            "cm run: hold: build claimable=2 capacity_left=2 starts_pending=0 (capacity or hourly ceiling)"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("cm run: settings:"), "{stderr}");
    assert_eq!(requests(&api, "/claims")[0].json()["card"], "card-1");
}

#[test]
fn invalid_run_ceiling_is_named_and_redacted_without_stopping_the_pass() {
    let rig = Rig::new();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    for bad in ["-1", "1.5", r#""private value, expected an integer""#] {
        rig.settings(&format!("{settings}\n[run]\nceiling = {bad}\n"));
        let mut api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
        api.copy_age = None;
        let api = api.serve();
        let runner = rig.run(&api, "60");
        calls(&api, "/v1/copies", 1);
        let stderr = text(&runner.stop()).1;
        assert!(requests(&api, "/starts").is_empty());
        assert!(
            stderr.contains("cm run: settings: settings.toml: run.ceiling"),
            "{bad}: {stderr}"
        );
        assert!(!stderr.contains("private value"), "{stderr}");
        assert!(!stderr.contains("cm run: hold: "), "{stderr}");
    }
}

#[test]
fn aged_unclaimed_starts_are_counted_for_the_hour_and_eligible_for_faults() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["card-1", "over-hour"], 2, 0)]);
    api.demand["lanes"][0]["starts_unclaimed"] = json!(5);
    for seq in 2..7 {
        api.events.push(start_event(seq, "build", rig.now - 600));
    }
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 1);
    runner.stop();
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert_eq!(requests(&api, "/claims")[0].json()["card"], "card-1");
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
        ("unconfigured", "claude-print", "model-b", "low"),
        ("absent", "claude-print", "model-b", "low"),
        ("memory", "claude-print", "model-b", "low"),
        ("slash", "claude-print", "model-b", "low"),
        ("claudebuild", "claude-print", "model-b", "low"),
        ("customclaude", "claude-print", "model-c", "high"),
        ("build", "codex-exec", "model-a", "high"),
    ]);
    // The reserved name and the slash must be refused even when the directory exists.
    for dir in ["account", "custom", "memory", "nested/profile"] {
        create(&rig.path(&format!("home/.claude-{dir}")));
    }
    rig.settings(
        &[
            default_harnesses(),
            rig.lane_settings("unconfigured", ""),
            rig.lane_settings("absent", r#"profile = "missing""#),
            rig.lane_settings("memory", r#"profile = "memory""#),
            rig.lane_settings("slash", r#"profile = "nested/profile""#),
            rig.lane_settings("claudebuild", r#"profile = "account""#),
            rig.lane_settings("customclaude", r#"profile = "custom""#),
            rig.lane_settings("build", r#"profile = "missing-codex-profile""#),
        ]
        .concat(),
    );
    let api = rig
        .basic(vec![
            lane("unconfigured", &["unconfigured-card"], 1, 0),
            lane("absent", &["absent-card"], 1, 0),
            lane("memory", &["memory-card"], 1, 0),
            lane("slash", &["slash-card"], 1, 0),
            lane("claudebuild", &["claude-card"], 1, 0),
            lane("customclaude", &["custom-card"], 1, 0),
            lane("build", &["card-1"], 1, 0),
        ])
        .serve();
    let mut command = rig.cmd(&api);
    command.env("CLAUDE_CONFIG_DIR", rig.path("home/.claude-parent"));
    let runner = rig.run_with(command, "60");
    calls(&api, "/asks", 3);
    let out = runner.stop();
    let (stdout, stderr) = text(&out);
    assert!(
        stderr.contains("unconfigured: no Claude profile in settings"),
        "{stderr}"
    );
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
            .any(|line| line.contains("card=custom-card profile=custom"))
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.contains("card=card-1 profile=-"))
    );
    assert_eq!(requests(&api, "/starts").len(), 3);
    for req in requests(&api, "/claims") {
        let lane = req.path.split('/').nth(5).unwrap();
        let (card, kit, profile) = match lane {
            "claudebuild" => ("claude-card", "model-b low", "account"),
            "customclaude" => ("custom-card", "model-c high", "custom"),
            "build" => ("card-1", "model-a high", "none"),
            _ => panic!("unexpected claim on {lane}"),
        };
        let profile = if profile == "none" {
            profile.to_owned()
        } else {
            std::path::absolute(rig.path(&format!("home/.claude-{profile}")))
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };
        rig.assert_worker(&req, lane, card, kit, &profile);
    }
}

#[test]
fn each_bad_lane_names_its_reason_and_the_good_lane_starts() {
    let rig = Rig::new();
    rig.configure(&[
        ("unsupported", "claude-cli", "model-a", "high"),
        ("uncommanded", "claude-print", "model-a", "high"),
        ("unconfigured", "codex-exec", "model-a", "high"),
        ("relative", "codex-exec", "model-a", "high"),
        ("build", "codex-exec", "model-a", "high"),
    ]);
    create(&rig.path("home/.claude-example"));
    rig.settings(
        &[
            "[harnesses]\ncodex-exec = [\"harness\", \"{model}\", \"{effort}\"]\nclaude-cli = [\"harness\"]\n".to_owned(),
            rig.lane_settings("unsupported", r#"profile = "example""#),
            rig.lane_settings("uncommanded", r#"profile = "example""#),
            "\n[lanes.unconfigured]\nlogs = \"logs/unconfigured\"\n".to_owned(),
            rig.lane_origin("relative", Path::new("./local:origin.git"), ""),
            rig.lane_settings("build", ""),
        ]
        .concat(),
    );
    let api = rig
        .basic(vec![
            lane("unlisted", &["unlisted-card"], 1, 0),
            lane("unsupported", &["unsupported-card"], 1, 0),
            lane("uncommanded", &["uncommanded-card"], 1, 0),
            lane("unconfigured", &["unconfigured-card"], 1, 0),
            lane("relative", &["relative-card"], 1, 0),
            lane("build", &["card-1"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let out = runner.stop();
    let stderr = text(&out).1;
    for diagnosis in [
        "unlisted: no model row in the lane table",
        "unsupported: unsupported harness claude-cli",
        "uncommanded: harness claude-print has no command",
        "unconfigured: no origin in settings, no worktrees in settings",
        "relative: origin must be an absolute path or a network address",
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
    let demands = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let pass = demands.get();
            demands.set(pass + 1);
            match pass {
                0 => held.recv_timeout(WAIT).unwrap(),
                1 => {
                    return (
                        200,
                        json!({"lanes": [lane("build", &["card-3"], 1, 0)]}).to_string(),
                    );
                }
                _ => return (200, json!({"lanes": []}).to_string()),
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
    rig.lane_table(&[("build", "codex-exec", "model-b", "low")], &[]);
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
        for (scope, lifetime) in [("run", "330m"), ("read", "7h")] {
            let out = cm(
                "http://127.0.0.1:1",
                &rig.path("tokens"),
                &[
                    "--epoch",
                    "demo",
                    "token",
                    "mint",
                    "--key",
                    rig.key.to_str().unwrap(),
                    "--scope",
                    scope,
                    "--for",
                    lifetime,
                ],
            );
            assert!(out.status.success(), "{:?}", text(&out));
        }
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
                        admin || path.ends_with("read.jwt"),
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
        let mut lines = stderr.lines();
        pass_time(lines.next().unwrap());
        if admin {
            assert!(
                stderr.contains("renewal:") && stderr.contains("is an admin token"),
                "{stderr}"
            );
        } else {
            assert_eq!(lines.next(), None, "{stderr}");
        }
    }
}

#[test]
fn a_failed_duty_keeps_the_daily_copy_and_later_passes_running() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["card-1"], 0, 0)]);
    api.events[0]["at"] = json!(rig.now - 90_000);
    api.copy_age = None;
    let demands = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && demands.get() == 0 {
            demands.set(1);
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
    let demands = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let pass = demands.get();
            demands.set(pass + 1);
            match pass {
                0 => held.recv_timeout(WAIT).unwrap(),
                1 => next.send(Instant::now()).unwrap(),
                _ => {}
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "5");
    calls(&api, DEMAND, 1);
    thread::sleep(Duration::from_millis(5100));
    let released = Instant::now();
    release.send(()).unwrap();
    let second = began.recv_timeout(WAIT).unwrap();
    let out = runner.stop();
    let (stdout, stderr) = text(&out);
    assert!(!stdout.contains(PASS_LINE), "{stdout}");
    let passes: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with(PASS_LINE))
        .collect();
    assert_eq!(passes.len(), 2, "{stderr}");
    assert!(pass_time(passes[1]) >= pass_time(passes[0]) + 5, "{stderr}");
    assert!(second.duration_since(released) < Duration::from_secs(4));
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
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    thread::sleep(Duration::from_millis(100));
    let stderr = text(&runner.stop()).1;
    let lines: Vec<_> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "{stderr}");
    pass_time(lines[0]);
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

#[test]
fn interrupt_during_events_reports_the_read_failure_before_exiting() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let (release, held) = mpsc::channel();
    let api = StandIn::start(move |req, _| {
        if req.path.split('?').next() == Some(EVENTS) {
            held.recv_timeout(WAIT).unwrap();
            return (503, problem("store", "events unavailable"));
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, EVENTS, 1);
    runner.interrupt();
    release.send(()).unwrap();
    let out = runner.finish();
    let (_, stderr) = text(&out);
    let (pass, failure) = stderr.split_once('\n').unwrap();
    pass_time(pass);
    assert_eq!(
        failure,
        "cm run: demand: the events could not be read: the API failed: store: events unavailable\n"
    );
    assert_eq!(api.requests().len(), 2);
}

#[derive(Clone, Copy)]
enum StartReply {
    Started,
    WrongLaunch,
    Lost,
    Refused,
    Retry,
}

fn interrupt_pending_start(rig: &Rig, reply: StartReply) -> (StandIn, Output) {
    interrupt_pending_start_with(rig, reply, |api| rig.cmd(api), || {})
}

fn interrupt_pending_start_with(
    rig: &Rig,
    reply: StartReply,
    command: impl FnOnce(&StandIn) -> Command,
    invalidate: impl FnOnce(),
) -> (StandIn, Output) {
    let api = rig.basic(vec![lane("build", &["card-1", "card-2"], 2, 0)]);
    let recorded = rig.path("recorded-start");
    let (release, held) = mpsc::channel();
    let first_start = Cell::new(true);
    let api = StandIn::start_with(move |req, _| {
        if req.path.ends_with("/starts") && first_start.replace(false) {
            held.recv_timeout(WAIT).unwrap();
            match reply {
                StartReply::Lost => {
                    // Record the write, then lose the reply and drop the listener.
                    let body = req.json();
                    fs::write(&recorded, body["launch"].as_str().unwrap()).unwrap();
                    return Reply::Stop;
                }
                StartReply::Refused => {
                    return (409, problem("nothing_claimable", "final refusal")).into();
                }
                StartReply::Retry => return (503, problem("store", "try again")).into(),
                StartReply::WrongLaunch => {
                    return (200, json!({"lane": "build", "launch": "other"}).to_string()).into();
                }
                StartReply::Started => {}
            }
        }
        api.answer(req).into()
    });
    let mut command = command(&api);
    command.env("CM_PATIENCE_SECONDS", "8");
    let runner = rig.run_with(command, "60");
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
    let (api, out) = interrupt_pending_start(&rig, StartReply::Started);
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
    let (api, out) = interrupt_pending_start(&rig, StartReply::Retry);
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
    let (api, out) = interrupt_pending_start(&rig, StartReply::Lost);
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
    let (api, out) = interrupt_pending_start(&rig, StartReply::Refused);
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
    let (api, out) = interrupt_pending_start(&rig, StartReply::WrongLaunch);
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
fn interrupt_logs_the_confirmed_launch_if_clone_fails() {
    let rig = Rig::new();
    let origin = rig.path("origin.git");
    let (api, out) = interrupt_pending_start_with(
        &rig,
        StartReply::Started,
        |api| rig.cmd(api),
        || fs::rename(&origin, rig.path("unavailable-origin.git")).unwrap(),
    );
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    assert!(requests(&api, "/claims").is_empty());
    let launch = starts[0].json()["launch"].as_str().unwrap().to_owned();
    let (stdout, stderr) = text(&out);
    assert!(stdout.is_empty());
    assert!(
        stderr.lines().any(|line| line.contains(&launch)
            && line.contains("git clone")
            && line.contains("does not exist")),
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
        StartReply::Started,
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
        let out = rig.cmd(&api).arg("run").args(flags).output().unwrap();
        let stderr = text(&out).1;
        assert_eq!(out.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains(why), "{stderr}");
    }
    let out = rig
        .cmd(&api)
        .args(["run", "--loop", "--help"])
        .output()
        .unwrap();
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
    for detail in [
        "weekly usage gauge before starts",
        r#"push_through = [{ account = "codex", until = "<RFC 3339 reset time>" }]"#,
        "claude:<profile>",
    ] {
        assert!(help.contains(detail), "{detail}: {help}");
    }
    assert!(api.requests().is_empty());
}
