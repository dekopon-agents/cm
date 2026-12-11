//! Run the actual loop and its workers with a local Git origin and a stand-in API.

mod common;

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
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

    fn checkout_only_origin(&self, url: &str) {
        sh(&self.checkout, &["remote", "remove", "origin"]);
        let dir = sh(&self.checkout, &["rev-parse", "--absolute-git-dir"]);
        let config = self.path("checkout-origin");
        sh(
            &self.checkout,
            &[
                "config",
                "--file",
                config.to_str().unwrap(),
                "remote.origin.url",
                url,
            ],
        );
        // With no trailing slash the condition matches only the checkout's Git
        // directory. The linked worktree needs to carry its own origin.
        sh(
            &self.checkout,
            &[
                "config",
                &format!(
                    "includeIf.gitdir:{}.path",
                    dir.replace('[', "\\[").replace('*', "\\*")
                ),
                config.to_str().unwrap(),
            ],
        );
        assert_eq!(sh(&self.checkout, &["remote", "get-url", "origin"]), url);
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
            .args(["--epoch", "demo"]);
        command
    }

    fn work(&self, api: &StandIn, tree: &Path, launch: &str) -> Runner {
        Runner(Some(
            self.cmd(api)
                .args(["work", "--worktree"])
                .arg(tree)
                .args(["--lane", "build", "--card", "card-1", "--launch", launch])
                .args(["--", "harness", "model-a", "high"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .process_group(0)
                .spawn()
                .unwrap(),
        ))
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
claude-print = ["harness", "{model}", "{effort}"]
claude-cli = ["claude", "-p", "{model}", "{effort}"]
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

#[test]
fn a_worker_uses_its_checkouts_relative_origin() {
    let rig = Rig::new();
    sh(
        &rig.checkout,
        &["remote", "set-url", "origin", "../origin.git"],
    );
    sh(&rig.checkout, &["ls-remote", "origin", "refs/heads/main"]);
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "20");
    let claims = calls(&api, "/claims", 1);
    calls(&api, "/asks", 1);
    runner.stop();
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
    assert_eq!(
        sh(&rig.checkout, &["remote", "get-url", "origin"]),
        "../origin.git"
    );
}

#[test]
fn a_checkout_conditional_absolute_origin_is_available_to_the_worker() {
    let mut rig = Rig::new();
    // The linked Git directory contains both a quote and literal glob characters.
    let renamed = rig.path("clone '[test]*");
    fs::rename(&rig.checkout, &renamed).unwrap();
    rig.checkout = renamed;
    rig.configure(&[("build", "codex-exec", "model-a", "high")]);
    let origin = rig.path("origin.git");
    rig.checkout_only_origin(origin.to_str().unwrap());
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let out = runner.stop();
    assert!(text(&out).1.is_empty(), "{:?}", text(&out));
    calls(&api, "/asks", 1);
    let claims = requests(&api, "/claims");
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
}

#[test]
fn a_relative_lane_origin_leaves_other_repositories_and_submodules_alone() {
    let rig = Rig::new();
    let other = repository(&rig.path("other"), &[("elsewhere", "a different tree\n")]);
    let submodule = repository(&rig.path("dependency"), &[("dependency", "submodule\n")]);
    commit(&submodule, &[("dependency", "second commit\n")], "update");
    sh(
        &rig.checkout,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "../dependency/origin.git",
            "vendor",
        ],
    );
    commit(&rig.checkout, &[], "add submodule");
    sh(
        &rig.checkout,
        &["remote", "set-url", "origin", "../origin.git"],
    );
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
git -C "$HOME/../other/work" push origin HEAD:refs/heads/own-origin
push=$?
git -c protocol.file.allow=always submodule update --init
submodule=$?
printf 'push=%s submodule=%s\n' "$push" "$submodule"
{HARNESS}
"#
        ),
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let claims = requests(&api, "/claims");
    let req = claims[0].json();
    let launch = req["launch"].as_str().unwrap();
    let tree = rig.path(&format!("trees/build/{launch}"));
    let log = fs::read_to_string(rig.path(&format!("logs/build/{launch}.log"))).unwrap();
    assert!(log.contains("push=0 submodule=0"), "{log}");
    assert_eq!(
        sh(
            &rig.path("other/origin.git"),
            &["rev-parse", "refs/heads/own-origin"]
        ),
        sh(&other, &["rev-parse", "HEAD"])
    );
    assert!(sh(&rig.path("origin.git"), &["branch", "--list", "own-origin"]).is_empty());
    assert_eq!(
        sh(&tree.join("vendor"), &["rev-parse", "HEAD"]),
        sh(&submodule, &["rev-parse", "HEAD"])
    );
}

#[test]
fn relative_origin_preserves_distinct_fetch_and_push_urls_and_git_rewrites() {
    let rig = Rig::new();
    sh(
        rig.dir.path(),
        &["init", "-q", "--bare", "push'copy=worker.git"],
    );
    sh(&rig.checkout, &["config", "url.../.insteadOf", "example:"]);
    sh(
        &rig.checkout,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            "../push'copy=worker.git",
        ],
    );
    tool(
        &rig.path("bin"),
        "harness",
        &format!("git push origin HEAD:refs/heads/worker-test || exit 1\n{HARNESS}"),
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let mut command = rig.cmd(&api);
    command.env(
        "GIT_CONFIG_PARAMETERS",
        "'remote.origin.url=' 'remote.origin.url=example:origin.git'",
    );
    let runner = rig.run_with(command, "20");
    let claims = calls(&api, "/claims", 1);
    calls(&api, "/asks", 1);
    runner.stop();
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
    let pushed = sh(
        &rig.path("push'copy=worker.git"),
        &["rev-parse", "refs/heads/worker-test"],
    );
    assert_eq!(pushed, sh(&rig.checkout, &["rev-parse", "HEAD"]));
    assert!(
        sh(
            &rig.path("origin.git"),
            &["branch", "--list", "worker-test"]
        )
        .is_empty()
    );
}

#[test]
fn a_git_that_keeps_an_extra_origin_url_cannot_start_the_worker() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let command = rig.git_wrapper(
        &api,
        r#"
case "${GIT_CONFIG_PARAMETERS-}:$*" in
    *cm-loop-origin*:"-C "*" remote -v")
        "$CM_TEST_REAL_GIT" "$@" || exit $?
        printf 'origin\t%s (push)\n' "$HOME/../other.git"
        exit 0
        ;;
esac
"#,
    );
    let runner = rig.run_with(command, "60");
    calls(&api, "/health", 1);
    let out = runner.stop();
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    let launch = starts[0].json()["launch"].as_str().unwrap().to_owned();
    let (stdout, stderr) = text(&out);
    assert!(stdout.is_empty() && requests(&api, "/claims").is_empty());
    assert!(
        stderr.lines().any(|line| line.contains(&launch)
            && line.contains("Git did not apply the checkout's origin URLs")),
        "{stderr}"
    );
}

#[test]
fn interrupt_during_local_setup_does_not_kill_a_confirmed_start() {
    let rig = Rig::new();
    let api = rig
        .basic(vec![lane("build", &["card-1", "card-2"], 2, 0)])
        .serve();
    let command = rig.git_wrapper(
        &api,
        r#"
for last; do :; done
if [ "$last" = --git-dir ] && [ ! -f "$HOME/local-setup" ]; then
    touch "$HOME/local-setup"
    i=0
    while [ ! -f "$HOME/finish-local-setup" ] && [ "$i" -lt 100 ]; do
        sleep .05
        i=$((i + 1))
    done
fi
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
fn a_released_card_runs_again_in_a_new_worktree() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
if [ ! -f "$HOME/first-attempt" ]; then
    touch "$HOME/first-attempt"
    echo committed > prior-commit
    git add prior-commit && git commit -qm 'Keep earlier work' || exit 2
    printf 'kept from the first attempt\n' > prior-edit
    exit 1
fi
{HARNESS}
"#
        ),
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let demands = AtomicUsize::new(0);
    let claims = AtomicUsize::new(0);
    let released = AtomicBool::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let count = demands.load(Ordering::SeqCst);
            let allowed = 1 + usize::from(released.load(Ordering::SeqCst));
            if count >= allowed {
                return (200, json!({"lanes": []}).to_string());
            }
            demands.store(count + 1, Ordering::SeqCst);
        }
        if req.path.ends_with("/release") {
            released.store(true, Ordering::SeqCst);
        }
        if req.path.ends_with("/claims") && claims.fetch_add(1, Ordering::SeqCst) > 0 {
            let (_, body) = api.answer(req);
            let mut claimed: Value = serde_json::from_str(&body).unwrap();
            claimed["generation"] = json!(2);
            return (200, claimed.to_string());
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 1);
    runner.stop();
    let releases = requests(&api, "/release");
    assert_eq!(releases.len(), 1);
    assert!(
        releases[0].json()["reason"]
            .as_str()
            .unwrap()
            .contains("command failed")
    );
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 2);
    let first = claims[0].json();
    let second = claims[1].json();
    assert_ne!(first["launch"], second["launch"]);
    let old = rig.path(&format!(
        "trees/build/{}",
        first["launch"].as_str().unwrap()
    ));
    let new = rig.path(&format!(
        "trees/build/{}",
        second["launch"].as_str().unwrap()
    ));
    assert_eq!(sh(&old, &["branch", "--show-current"]), "");
    assert_eq!(sh(&new, &["branch", "--show-current"]), "card/demo/card-1");
    assert_eq!(
        sh(&new, &["rev-parse", "HEAD"]),
        sh(&old, &["rev-parse", "HEAD"])
    );
    assert_eq!(
        fs::read_to_string(new.join("prior-commit")).unwrap(),
        "committed\n"
    );
    assert_eq!(
        fs::read_to_string(old.join("prior-edit")).unwrap(),
        "kept from the first attempt\n"
    );
    rig.assert_worker(&claims[1], "build", "card-1", "model-a high", "none");
}

#[test]
fn a_released_rebase_does_not_reserve_the_next_attempts_branch() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "edit-rebase",
        r#"sed 's/^pick /edit /' "$1" > "$1.tmp" && mv "$1.tmp" "$1""#,
    );
    retry_with_detached_head(&rig, "git -c sequence.editor=edit-rebase rebase -i HEAD~");
}

#[test]
fn a_released_bisect_does_not_reserve_the_next_attempts_branch() {
    let rig = Rig::new();
    retry_with_detached_head(&rig, "git bisect start HEAD HEAD~2");
}

fn retry_with_detached_head(rig: &Rig, operation: &str) {
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
if [ ! -f "$HOME/first-attempt" ]; then
    touch "$HOME/first-attempt"
    git commit -qm first --allow-empty && git commit -qm second --allow-empty || exit 2
    {operation} || exit 3
    if git symbolic-ref --quiet HEAD; then exit 4; fi
    git rev-parse HEAD > "$HOME/prior-head"
    printf 'staged in the previous worktree\n' > staged
    git add staged || exit 5
    echo preserved > prior-edit
    exit 1
fi
{HARNESS}
"#
        ),
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let issued = AtomicUsize::new(0);
    let released = AtomicBool::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let count = issued.load(Ordering::SeqCst);
            let allowed = 1 + usize::from(released.load(Ordering::SeqCst));
            if count >= allowed {
                return (200, json!({"lanes": []}).to_string());
            }
            issued.store(count + 1, Ordering::SeqCst);
        }
        if req.path.ends_with("/release") {
            released.store(true, Ordering::SeqCst);
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    let releases = calls(&api, "/release", 1);
    assert!(
        releases[0].json()["reason"]
            .as_str()
            .unwrap()
            .contains("exit status: 1"),
        "{:?}",
        releases[0].json()
    );
    calls(&api, "/asks", 1);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 2);
    let first = claims[0].json();
    let previous = rig.path(&format!(
        "trees/build/{}",
        first["launch"].as_str().unwrap()
    ));
    assert_eq!(sh(&previous, &["branch", "--show-current"]), "");
    assert_eq!(
        sh(&previous, &["rev-parse", "HEAD"]),
        fs::read_to_string(rig.path("home/prior-head"))
            .unwrap()
            .trim()
    );
    assert_eq!(
        sh(&previous, &["show", ":staged"]),
        "staged in the previous worktree"
    );
    assert_eq!(
        fs::read_to_string(previous.join("prior-edit")).unwrap(),
        "preserved\n"
    );
    rig.assert_worker(&claims[1], "build", "card-1", "model-a high", "none");
}

#[test]
fn a_loop_attempt_can_follow_a_released_standalone_worker() {
    let rig = Rig::new();
    let old = rig.path("standalone");
    sh(
        &rig.checkout,
        &["worktree", "add", "--detach", old.to_str().unwrap()],
    );
    tool(
        &rig.path("bin"),
        "harness",
        &format!("if [ \"${{PWD##*/}}\" = standalone ]; then exit 1; fi\n{HARNESS}"),
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    rig.work(&api, &old, "standalone").finish();
    assert_eq!(requests(&api, "/release").len(), 1);
    assert_eq!(sh(&old, &["branch", "--show-current"]), "card/demo/card-1");
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 2);
    assert_eq!(sh(&old, &["branch", "--show-current"]), "");
    rig.assert_worker(&claims[1], "build", "card-1", "model-a high", "none");
}

#[test]
fn a_worker_keeps_its_worktree_while_awaiting_a_report_reply() {
    let rig = Rig::new();
    let old = rig.path("standalone");
    sh(
        &rig.checkout,
        &["worktree", "add", "--detach", old.to_str().unwrap()],
    );
    let api = rig.basic(Vec::new());
    let (reply, held) = mpsc::channel();
    let reporting = StandIn::start(move |req, _| {
        if req.path.ends_with("/asks") {
            held.recv_timeout(WAIT).unwrap();
        }
        api.answer(req)
    });
    let first = rig.work(&reporting, &old, "first");
    calls(&reporting, "/asks", 1);
    let reassigned = rig.basic(Vec::new()).serve();
    let out = rig.work(&reassigned, &old, "second").output();
    reply.send(()).unwrap();
    first.finish();
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).1.contains("a worker is still using worktree"));
    assert!(reassigned.requests().is_empty());
}

#[test]
fn a_failed_setup_preserves_handoff_of_the_previous_branch() {
    let rig = Rig::new();
    let old = rig.path("standalone");
    sh(
        &rig.checkout,
        &["worktree", "add", "--detach", old.to_str().unwrap()],
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        let (status, body) = api.answer(req);
        if req.path.ends_with("/claims") && req.json()["launch"] == "setup-fails" {
            let mut claim: Value = serde_json::from_str(&body).unwrap();
            claim["claim"] = json!("claim-broken");
            claim["target"]["branch"] = json!("missing-pr-branch");
            claim["target"]["pull"] = json!(1);
            return (status, claim.to_string());
        }
        (status, body)
    });
    rig.work(&api, &old, "standalone").finish();
    let out = rig.work(&api, &old, "setup-fails").output();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out)
            .1
            .contains("origin has no branch missing-pr-branch")
    );
    assert_eq!(sh(&old, &["branch", "--show-current"]), "card/demo/card-1");

    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 2);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 3);
    assert_eq!(sh(&old, &["branch", "--show-current"]), "");
    rig.assert_worker(&claims[2], "build", "card-1", "model-a high", "none");
}

#[test]
fn a_missing_locked_worktree_does_not_block_an_unrelated_branch() {
    let rig = Rig::new();
    let old = rig.path("offline");
    sh(
        &rig.checkout,
        &[
            "worktree",
            "add",
            "--detach",
            "--lock",
            old.to_str().unwrap(),
        ],
    );
    fs::rename(&old, rig.path("moved")).unwrap();
    sh(&rig.checkout, &["branch", "card/demo/card-1"]);

    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 1);
    rig.assert_worker(&claims[0], "build", "card-1", "model-a high", "none");
}

#[test]
fn a_standalone_worker_reusing_a_loop_worktree_keeps_its_branch_while_running() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
if [ ! -e "$HOME/reuse" ]; then exit 1; fi
{HARNESS}
"#
        ),
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let first = rig.run(&api, "60");
    calls(&api, "/release", 1);
    first.stop();
    let claim = requests(&api, "/claims")[0].json();
    let launch = claim["launch"].as_str().unwrap();
    let old = rig.path(&format!("trees/build/{launch}"));
    fs::write(rig.path("home/reuse"), "").unwrap();
    fs::write(rig.path("home/hold-worker"), "").unwrap();
    let standalone = rig.work(&api, &old, launch);
    until(|| old.join("worker-ready").exists().then_some(()));
    let second = rig.run(&api, "60");
    calls(&api, "/claims", 3);
    // With branch ownership intact, the next claim is given back before its
    // harness runs. The original worktree stays attached for its active worker.
    let next = requests(&api, "/claims")[2].json();
    let next_tree = rig.path(&format!("trees/build/{}", next["launch"].as_str().unwrap()));
    until(|| {
        (requests(&api, "/release").len() == 2 || next_tree.join("worker-ready").exists())
            .then_some(())
    });
    let old_branch = sh(&old, &["branch", "--show-current"]);
    fs::write(rig.path("home/let-worker-finish"), "").unwrap();
    standalone.finish();
    calls(&api, "/asks", 1);
    second.stop();
    assert_eq!(old_branch, "card/demo/card-1");
    assert_eq!(requests(&api, "/release").len(), 2);
    assert!(!next_tree.join("worker-ready").exists());
}

#[test]
fn rework_adopts_the_submitted_branch_in_a_new_worktree() {
    let rig = Rig::new();
    rig.checkout_only_origin("../origin.git");
    tool(
        &rig.path("bin"),
        "gh",
        r#"url=https://forge.example.invalid/o/r/pull/1
case "$1 $2" in
"pr list") printf '[]\n' ;;
"pr create") printf '%s\n' "$url" ;;
"pr view") printf '{"url":"%s","headRefOid":"%s","isCrossRepository":false,"state":"OPEN"}\n' "$url" "$(git rev-parse HEAD)" ;;
*) exit 1 ;;
esac"#,
    );
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
if [ ! -e "$HOME/submitted" ]; then
    touch "$HOME/submitted"
    echo first > submitted-change
    printf '{{"summary":"Submit the change"}}' > .cm/result.json
    exit 0
fi
test "$(cat submitted-change)" = first || exit 1
{HARNESS}
"#
        ),
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let demands = AtomicUsize::new(0);
    let submitted = AtomicBool::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let allowed = 1 + usize::from(submitted.load(Ordering::SeqCst));
            let count = demands.load(Ordering::SeqCst);
            if count >= allowed {
                return (200, json!({"lanes": []}).to_string());
            }
            demands.store(count + 1, Ordering::SeqCst);
        }
        if req.path.ends_with("/result") {
            submitted.store(true, Ordering::SeqCst);
        }
        if req.path.ends_with("/claims") && submitted.load(Ordering::SeqCst) {
            let (_, body) = api.answer(req);
            let mut claim: Value = serde_json::from_str(&body).unwrap();
            claim["generation"] = json!(2);
            claim["target"]["pull"] = json!(1);
            return (200, claim.to_string());
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 1);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 2);
    let old = claims[0].json();
    let new = claims[1].json();
    assert_ne!(old["launch"], new["launch"]);
    let submissions = requests(&api, "/result");
    assert_eq!(submissions.len(), 1);
    let result = submissions[0].json();
    let tree = rig.path(&format!("trees/build/{}", new["launch"].as_str().unwrap()));
    assert_eq!(
        result["revision"]["head"],
        sh(&tree, &["rev-parse", "HEAD"])
    );
    rig.assert_worker(&claims[1], "build", "card-1", "model-a high", "none");
}

#[test]
fn a_live_attempt_keeps_its_branch_and_a_crashed_attempt_leaves_it_available() {
    let rig = Rig::new();
    tool(
        &rig.path("bin"),
        "harness",
        &format!(
            r#"
if [ ! -e "$HOME/active" ]; then
    ps -o ppid= -p "$$" > "$HOME/worker-pid"
    touch "$HOME/active"
    sleep 12
    exit 1
fi
{HARNESS}
"#
        ),
    );
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let allowed = Arc::new(AtomicUsize::new(1));
    let demand_limit = allowed.clone();
    let issued = AtomicUsize::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let count = issued.load(Ordering::SeqCst);
            if count >= demand_limit.load(Ordering::SeqCst) {
                return (200, json!({"lanes": []}).to_string());
            }
            issued.store(count + 1, Ordering::SeqCst);
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    let active = rig.path("home/active");
    until(|| active.exists().then_some(()));
    let claims = requests(&api, "/claims");
    let first = claims[0].json();
    let old = rig.path(&format!(
        "trees/build/{}",
        first["launch"].as_str().unwrap()
    ));
    let worker_pid = fs::read_to_string(rig.path("home/worker-pid")).unwrap();
    let worker_pid: u32 = worker_pid.trim().parse().unwrap();
    allowed.store(2, Ordering::SeqCst);
    let releases = calls(&api, "/release", 1);
    assert!(
        releases[0].json()["reason"]
            .as_str()
            .unwrap()
            .contains("a worker is still using branch card/demo/card-1")
    );
    assert_eq!(sh(&old, &["branch", "--show-current"]), "card/demo/card-1");
    assert!(
        Command::new("kill")
            .args(["-s", "KILL", "--", &worker_pid.to_string()])
            .status()
            .unwrap()
            .success()
    );
    allowed.store(3, Ordering::SeqCst);
    calls(&api, "/asks", 1);
    runner.stop();
    let claims = requests(&api, "/claims");
    assert_eq!(claims.len(), 3);
    assert_eq!(sh(&old, &["branch", "--show-current"]), "");
    rig.assert_worker(&claims[2], "build", "card-1", "model-a high", "none");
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
        ("unconfigured", "claude-print", "model-b", "low"),
        ("absent", "claude-cli", "model-b", "low"),
        ("memory", "claude-print", "model-b", "low"),
        ("slash", "claude-print", "model-b", "low"),
        ("claudebuild", "claude-print", "model-b", "low"),
        ("customclaude", "claude-cli", "model-c", "high"),
        ("build", "codex-exec", "model-a", "high"),
    ]);
    tool(
        &rig.path("bin"),
        "claude",
        "test \"$1\" = -p || exit 1\nshift\nexec harness \"$@\"",
    );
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
            rig.lane_settings("build", ""),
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
            match demands.fetch_add(1, Ordering::SeqCst) {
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
    let started = AtomicBool::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && started.load(Ordering::SeqCst) {
            return (200, json!({"lanes": []}).to_string());
        }
        if req.path.ends_with("/starts") {
            started.store(true, Ordering::SeqCst);
        }
        api.answer(req)
    });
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
    assert!(api.requests().is_empty());
}
