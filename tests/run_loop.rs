//! Run the actual loop and its workers with a local Git origin and a stand-in API.

#![allow(clippy::disallowed_methods)]

#[path = "run_loop/adjudicate.rs"]
mod adjudicate;
#[path = "run_loop/archive.rs"]
mod archive;
#[path = "run_loop/blocked.rs"]
mod blocked;
#[path = "run_loop/claude.rs"]
mod claude;
#[path = "run_loop/cleanup.rs"]
mod cleanup;
mod common;
#[path = "run_loop/drain.rs"]
mod drain;
#[path = "run_loop/ended.rs"]
mod ended;
#[path = "run_loop/engines.rs"]
mod engines;
#[path = "run_loop/exports.rs"]
mod exports;
#[path = "run_loop/gauges.rs"]
mod gauges;
#[path = "run_loop/idle.rs"]
mod idle;
#[path = "run_loop/instructions.rs"]
mod instructions;
#[path = "run_loop/lanes.rs"]
mod lanes;
#[path = "run_loop/logging.rs"]
mod logging;
#[path = "run_loop/merge.rs"]
mod merge;
#[path = "run_loop/mergiraf.rs"]
mod mergiraf;
#[path = "run_loop/named.rs"]
mod named;
#[path = "run_loop/operator.rs"]
mod operator;
#[path = "run_loop/permissions.rs"]
mod permissions;
#[path = "run_loop/preceptor.rs"]
mod preceptor;
#[path = "run_loop/recovery.rs"]
mod recovery;
#[path = "run_loop/references.rs"]
mod references;
#[path = "run_loop/refresh.rs"]
mod refresh;
#[path = "run_loop/refusals.rs"]
mod refusals;
#[path = "run_loop/register.rs"]
mod register;
#[path = "run_loop/release.rs"]
mod release;
#[path = "run_loop/repositories.rs"]
mod repositories;
#[path = "run_loop/reviews.rs"]
mod reviews;
#[path = "run_loop/setup.rs"]
mod setup;
#[path = "run_loop/ship.rs"]
mod ship;
#[path = "run_loop/spend.rs"]
mod spend;
#[path = "run_loop/starts.rs"]
mod starts;
#[path = "run_loop/step_over.rs"]
mod step_over;
#[path = "run_loop/trace.rs"]
mod trace;
#[path = "run_loop/wake.rs"]
mod wake;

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

const DOCUMENT: &str = include_str!("../openapi/cm-api.json");
const DEMAND: &str = "/v1/epochs/demo/demand";
const BOARD: &str = "/v1/epochs/demo/board";
const EVENTS: &str = "/v1/epochs/demo/events";
const EVENTS_WAIT: &str = "/v1/epochs/demo/events/wait";
const UNREGISTERED: &str = "/v1/epochs/demo/unregistered";
const FACTS: &str = "/v1/epochs/demo/facts";
const LOOP: &str = "/v1/epochs/demo/loop";
const ARCHIVE: &str = "/v1/epochs/demo/archive";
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
printf '%s' "${CLAUDE_CODE_BASH_EDIT_DIFF:-none}" > edit-diff-seen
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

/// The lane table, in the rig's checkout of the card files' repository.
const LANES: &str = "cards/work/lanes.toml";

struct Rig {
    dir: tempfile::TempDir,
    key: PathBuf,
    now: u64,
}

#[cfg(target_os = "linux")]
impl Drop for Rig {
    fn drop(&mut self) {
        // A detached worker can outlive runner.stop() and recreate the rig to record spend.
        // It holds its log lock until it exits. Let it finish before TempDir removes the rig.
        if thread::panicking() {
            return;
        }
        let mut folders = vec![self.path("adjudicate/logs"), self.path("preceptor/logs")];
        let lanes = self.path("logs");
        if lanes.is_dir() {
            folders.extend(
                fs::read_dir(lanes)
                    .unwrap()
                    .map(|lane| lane.unwrap().path()),
            );
        }
        for folder in folders.into_iter().filter(|path| path.is_dir()) {
            for entry in fs::read_dir(folder).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "log")
                    && entry.file_type().unwrap().is_file()
                {
                    let log = fs::File::open(&path).unwrap();
                    until(|| match log.try_lock() {
                        Ok(()) => Some(()),
                        Err(fs::TryLockError::WouldBlock) => None,
                        Err(fs::TryLockError::Error(error)) => panic!("locking {path:?}: {error}"),
                    });
                }
            }
        }
    }
}

/// An ordinary loop can hard-link the debug binary instead of copying it at every start.
#[cfg(target_os = "linux")]
fn rig_dir(build: &Path, binary_device: u64) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;

    let mut builder = tempfile::Builder::new();
    builder.permissions(fs::Permissions::from_mode(0o700));
    let temp = std::env::temp_dir();
    if temp.metadata().unwrap().dev() != binary_device {
        match builder.tempdir_in(build) {
            Ok(dir) => return dir,
            Err(error) => eprintln!("making a rig in {build:?}: {error}; using {temp:?}"),
        }
    }
    builder.tempdir_in(temp).unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn rig_directories_are_private_and_fall_back_when_the_build_directory_is_unavailable() {
    let build = tempfile::tempdir().unwrap();
    let here = build.path().metadata().unwrap().dev();
    let other = here ^ 1;
    let file = build.path().join("file");
    fs::write(&file, "").unwrap();
    let temp = std::path::absolute(std::env::temp_dir()).unwrap();
    for (parent, device, expected) in [
        (build.path(), here, temp.as_path()),
        (build.path(), other, build.path()),
        (file.as_path(), other, temp.as_path()),
    ] {
        let dir = rig_dir(parent, device);
        let path = dir.path().to_owned();
        assert_eq!(path.parent(), Some(expected));
        assert_eq!(path.metadata().unwrap().mode() & 0o077, 0);
        drop(dir);
        assert!(!path.try_exists().unwrap());
    }
}

impl Rig {
    fn new() -> Self {
        #[cfg(target_os = "linux")]
        let dir = {
            let binary = Path::new(env!("CARGO_BIN_EXE_cm"));
            rig_dir(binary.parent().unwrap(), binary.metadata().unwrap().dev())
        };
        #[cfg(not(target_os = "linux"))]
        let dir = tempfile::tempdir().unwrap();
        repository(dir.path(), &[("source", "from the origin\n")]);
        repository(&dir.path().join("cards"), &[("README", "card files\n")]);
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
        rig.github("o/r", "origin.git");
        tool(&rig.path("bin"), "harness", HARNESS);
        tool(&rig.path("bin"), "codexbar", CODEXBAR);
        tool(&rig.path("bin"), "codex", "exit 2");
        tool(&rig.path("bin"), "claude", "exit 2");
        rig.configure(&[("build", "codex-exec", "model-a", "high")]);
        rig
    }

    fn path(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    /// Puts the bare repository `origin` on the rig's GitHub as `name`.
    fn github(&self, name: &str, origin: &str) {
        common::github(
            &self.path("home"),
            &self.path("github"),
            name,
            &self.path(origin),
        );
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
        fs::write(self.path(LANES), text).unwrap();
    }

    fn lane_settings(&self, lane: &str, extra: &str) -> String {
        format!("\n[lanes.{lane}]\n{extra}\n")
    }

    fn status(&self) -> Value {
        let path = self.path("settings.toml.status.json");
        until(|| {
            path.exists()
                .then(|| serde_json::from_slice(&fs::read(&path).unwrap()).unwrap())
        })
    }

    fn settings(&self, text: &str) {
        fs::write(self.path("settings.toml"), text).unwrap();
    }

    fn cmd(&self, api: &StandIn) -> Command {
        self.command(api, Path::new(env!("CARGO_BIN_EXE_cm")))
    }

    fn command(&self, api: &StandIn, exe: &Path) -> Command {
        let mut command = self.without_epoch(api, exe);
        command.args(["--epoch", "demo"]);
        command
    }

    fn without_epoch(&self, api: &StandIn, exe: &Path) -> Command {
        api.quota();
        let mut command = Command::new(exe);
        common::telemetry::isolate(&mut command);
        // Even from the rig root or a broken clone, Git must not find the enclosing checkout.
        #[cfg(target_os = "linux")]
        command.env("GIT_CEILING_DIRECTORIES", self.dir.path().parent().unwrap());
        command
            .current_dir(self.dir.path())
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", "tokens")
            .env("CM_PATIENCE_SECONDS", "3")
            .env("HOME", self.path("home"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env_remove("CLAUDE_CONFIG_DIR")
            .env("CODEX_HOME", self.path("codex"))
            .env_remove("CODEX_SQLITE_HOME")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env_remove("RUST_LOG");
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

    fn run_with(&self, command: Command, every: &str) -> Runner {
        self.run_with_args(command, every, &[])
    }

    fn run_with_args(&self, command: Command, every: &str, extra: &[&str]) -> Runner {
        self.run_with_settings(command, every, "settings.toml", extra)
    }

    fn run_with_settings(
        &self,
        mut command: Command,
        every: &str,
        settings: &str,
        extra: &[&str],
    ) -> Runner {
        // Keep short test intervals on the debug clock, including whole-second deploy tests.
        if let Ok(seconds @ 1..10) = every.parse::<u64>()
            && !command.get_envs().any(|(key, _)| key == "CM_TEST_EVERY_MS")
        {
            command.env("CM_TEST_EVERY_MS", (seconds * 1000).to_string());
        }
        // Named cards are a motorcade's.
        if extra.first() == Some(&"--card") {
            command.args(["motorcade", "--word", WORDS]);
        } else {
            command.args(["run", "--loop"]);
        }
        let child = command
            .args(["--every", every, "--key"])
            .arg(&self.key)
            .args(["--lanes", LANES, "--settings", settings])
            .args(extra)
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
            runs: RunStore::default(),
        }
    }

    fn assert_worker(&self, req: &Request, lane: &str, card: &str, kit: &str, profile: &str) {
        let body = req.json();
        assert_eq!(body["card"], card);
        let launch = body["launch"].as_str().unwrap();
        let tree = self.path(&format!("trees.noindex/{lane}/{launch}"));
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
        assert_eq!(
            sh(&tree, &["config", "remote.origin.url"]),
            "git@github.com:o/r.git"
        );
    }
}

fn default_harnesses() -> String {
    r#"
[harnesses]
codex-exec = ["harness", "{model}", "{effort}"]
claude-print = ["harness", "{model}", "{effort}"]
"#
    .to_owned()
        + PRICES
}

/// A row for each model the lane tables name.
const PRICES: &str = r#"
[prices]
model-a = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }
model-b = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }
claude-model-a = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }
claude-model-b = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }
claude-model-c = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }
"#;

/// What a test's motorcade says the owner said.
const WORDS: &str = "drop everything, these two first";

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

#[track_caller]
fn until<T>(condition: impl FnMut() -> Option<T>) -> T {
    wait_for("the runner", condition)
}

#[track_caller]
fn wait_for<T>(what: &str, mut condition: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(value) = condition() {
            return value;
        }
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[track_caller]
fn calls(api: &StandIn, suffix: &str, count: usize) -> Vec<Request> {
    until(|| {
        let calls = requests(api, suffix);
        (calls.len() >= count).then_some(calls)
    })
}

fn question_created(seq: usize, id: &str, commit: &str, text: &str) -> Value {
    json!({"seq":seq,"at":seq,"verb":"create","actor":"run","receipt":{"kind":"created","card":id},
        "event":{"verb":"create","lane":"disputes","file":{"reference":format!("cmrn:demo:card/{id}@{commit}"),"hash":sha256(text)}}})
}

fn question_view(created: &Value) -> Value {
    let card = created["receipt"]["card"].as_str().unwrap();
    let role = json!({"kind":"work","file":created["event"]["file"],"pin":1,
        "moves":0,"commits":[],"relies_on":[]});
    let mut view = repositories::card_view(card, "disputes", "work", role);
    view["history"] = json!([created]);
    view
}

fn questions(rig: &Rig) -> impl Fn(&Request) -> Option<(u16, String)> + use<> {
    let repo = rig.path("ledger/origin.git");
    let events = RefCell::new(Vec::<Value>::new());
    move |req| {
        if events_read(req) && !events.borrow().is_empty() {
            return Some((
                200,
                json!({"lineage":"l-1","page":"all","entries":*events.borrow()}).to_string(),
            ));
        }
        let path = req.path.strip_prefix("/v1/epochs/demo/cards/")?;
        if req.method == "GET" {
            let events = events.borrow();
            let created = events.iter().find(|row| row["receipt"]["card"] == path)?;
            return Some((200, question_view(created).to_string()));
        }
        let card = path.strip_suffix("/register")?;
        assert_eq!(req.method, "POST");
        assert_eq!(req.json(), json!({"lane":"disputes"}));
        quota::assert_scope(req, "run");
        let commit = sh(&repo, &["rev-parse", "main"]);
        let text = sh(
            &repo,
            &["show", &format!("main:store/factory/cards/demo/{card}.md")],
        ) + "\n";
        assert!(text.contains("lane = \"disputes\""));
        assert!(
            !sh(&repo, &["log", "-1", "--format=%B", "main"]).contains("Cm-Registration: explicit")
        );
        let seq = events.borrow().len() + 1;
        let created = question_created(seq, card, &commit, &text);
        let reply = json!({"repeated":false,"receipt":created["receipt"],"opened":[]});
        events.borrow_mut().push(created);
        Some((200, reply.to_string()))
    }
}

fn requests(api: &StandIn, suffix: &str) -> Vec<Request> {
    api.requests()
        .into_iter()
        .filter(|req| req.path.split('?').next().unwrap().ends_with(suffix))
        .collect()
}

const PASS_LINE: &str = "cm run: pass at ";

// Compare the original diagnostics separately from the tracing prefix and
// the additional lifecycle events.
fn messages(stderr: &str) -> impl Iterator<Item = &str> {
    stderr
        .lines()
        .map(|line| line.rsplit_once("}: ").map_or(line, |(_, message)| message))
}

fn run_lines(stderr: &str) -> impl Iterator<Item = &str> {
    messages(stderr).filter(|line| line.starts_with("cm run:"))
}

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

fn board(lanes: Value) -> Value {
    let cost =
        json!({"input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0, "unknown": 0});
    json!({"cards": [], "lanes": lanes, "costs": {"work": cost, "preflight": cost,
        "gate": cost, "triage": cost, "waste": cost}, "forces": 0, "preflight_rejections": 0})
}

struct Api {
    demand: Value,
    events: Vec<Value>,
    base: String,
    copy_age: Option<u64>,
    starts: RefCell<BTreeMap<String, BTreeSet<String>>>,
    runs: RunStore,
}

impl Api {
    fn serve(self) -> StandIn {
        StandIn::start(move |req, _| self.answer(req))
    }

    fn answer(&self, req: &Request) -> (u16, String) {
        let path = req.path.split('?').next().unwrap();
        let lane = path.split('/').nth(5).unwrap_or_default();
        let body = match path {
            "/v1/epochs/demo/runs" => return self.runs.answer(req),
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
            BOARD => board(json!([])),
            EVENTS => json!({"lineage": "l-1", "page": "all", "entries": self.events}),
            EVENTS_WAIT => json!(false),
            "/health" => {
                let mut health: Value = serde_json::from_str(HEALTH).unwrap();
                if let Some(age) = self.copy_age {
                    health["copy_age"] = json!(age);
                }
                health
            }
            FACTS if req.method == "GET" => {
                json!({"lineage":"l-1","at":1,"pass":1,"wanted":[]})
            }
            FACTS => json!({"lanes":[]}),
            LOOP | UNREGISTERED => json!({"epoch": "demo", "at": 1}),
            "/v1/copies" => json!({"copy": "copy-1", "at": 1}),
            ARCHIVE => json!({"cards": [], "left": 0}),
            "/openapi.json" => return (200, DOCUMENT.to_owned()),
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
            p if p.ends_with("/queue") => {
                let lanes = self.demand["lanes"].as_array().unwrap();
                let demand = lanes.iter().find(|row| row["lane"] == lane).unwrap();
                let cards = demand["claimable"].as_array().unwrap();
                let cards: Vec<_> = cards.iter().map(|card| card.as_str().unwrap()).collect();
                return (200, queue(lane, &cards));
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

    /// The answer to a review of a commit reading its own card. Only a stand-in that gives such
    /// a claim uses it: to any other, a card's read is a route it does not have.
    fn reviewed(&self, req: &Request) -> Option<(u16, String)> {
        let card = req.path.strip_prefix("/v1/epochs/demo/cards/")?;
        let read = json!({"kind": "commit", "commit": self.base});
        Some((200, repositories::review_view(card, read).to_string()))
    }
}

fn claimed(req: &Request, base: &str) -> Value {
    let body = req.json();
    let card = body["card"].as_str().unwrap();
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
    let trees = rig.path("trees.noindex/build");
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
            assert!(body.get("base").is_none());
            assert!(!trees.join(launch).exists(), "cloned before its claim");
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
    let status = Command::new("git")
        .current_dir(rig.path(&format!("trees.noindex/build/{launch}")))
        .args(["config", "--local", "--get", "cm.fixture"])
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1), "no config copied from origin");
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
        rig.path(&format!("trees.noindex/build/{launch}"))
            .canonicalize()
            .unwrap()
    );
}

/// A Git too old to push a pull-request card ends the loop, or a motorcade, before its first
/// pass, and `--check` says so.
#[test]
fn a_loop_on_git_older_than_2_46_starts_nothing() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let git = |version| {
        let script = format!(
            "for last; do :; done\n[ \"$last\" = --version ] && {{ echo 'git version {version}'; exit 0; }}"
        );
        rig.git_wrapper(&api, &script)
    };
    for extra in [&[][..], &["--card", "card-1"], &["--check"]] {
        let out = rig.run_with_args(git("2.43.0"), "60", extra).output();
        let err = text(&out).1;
        assert!(!out.status.success(), "{extra:?}: {err}");
        let refusal = "a pull-request card's push needs Git 2.46 or newer, and this is \"git version 2.43.0\"";
        assert!(err.contains(refusal), "{extra:?}: {err}");
        assert!(api.requests().is_empty(), "{extra:?}");
    }
    rig.run_with_args(git("2.46.0"), "60", &["--check"])
        .finish();
    let runner = rig.run_with(git("2.46.0"), "60");
    calls(&api, "/asks", 1);
    runner.stop();
}

#[test]
fn the_loop_launches_direct_workers_and_leaves_the_grant_to_cm_work() {
    for granted in [true, false] {
        let rig = Rig::new();
        let mut files = vec![("source", "from the adopting origin\n")];
        if granted {
            files.push((DIRECT_GRANT.0, "repository = \"o/direct\"\n"));
        }
        let work = repository(&rig.path("direct"), &files);
        let direct_base = sh(&work, &["rev-parse", "HEAD"]);
        rig.github("o/direct", "direct/origin.git");
        let profile = rig.path("home/.claude-account");
        create(&profile);
        token(&rig.path("tokens"), "demo", "work", Some("adopting"));
        rig.lane_table(
            &[
                ("adopting", "claude-print", "claude-model-b", "low"),
                ("build", "codex-exec", "model-a", "high"),
            ],
            &["adopting"],
        );
        rig.settings(
            &[
                default_harnesses(),
                rig.lane_settings("adopting", ""),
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
                let mut claim = claimed(req, &direct_base);
                claim["target"]["repository"] = json!("o/direct");
                (200, claim.to_string())
            } else {
                api.answer(req)
            }
        });
        let runner = rig.run(&api, "60");
        calls(&api, "/claim-card-2/asks", 1);
        let out = runner.stop();
        let (stdout, stderr) = text(&out);
        let lines: Vec<_> = run_lines(&stderr).collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        pass_time(lines[0]);
        let starts = requests(&api, "/starts");
        assert_eq!(starts.len(), 2);
        let direct_report = if granted { "asks" } else { "release" };
        calls(&api, &format!("/claim-card-1/{direct_report}"), 1);
        let claims = requests(&api, "/claims");
        assert_eq!(claims.len(), 2);
        let expected = [
            ("adopting", "card-1", "account", "o/direct", true),
            ("build", "card-2", "-", "o/r", false),
        ];
        assert_eq!(stdout.lines().count(), expected.len(), "{stdout}");
        for (lane, card, profile_name, repository, direct) in expected {
            let start = starts
                .iter()
                .find(|r| r.path.ends_with(&format!("/{lane}/starts")))
                .unwrap();
            let started = start.json();
            let launch = started["launch"].as_str().unwrap();
            let claim = claims
                .iter()
                .find(|req| req.path.ends_with(&format!("/{lane}/claims")))
                .unwrap()
                .json();
            assert_eq!(claim["launch"], launch);
            assert_eq!(claim["card"], card);
            let clone = rig.path(&format!("trees.noindex/{lane}/{launch}"));
            let line = stdout
                .lines()
                .find(|line| line.starts_with(&format!("lane={lane} ")))
                .unwrap();
            let (fields, path) = line.split_once(" clone=").unwrap();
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
                sh(&clone, &["config", "remote.origin.url"]),
                format!("git@github.com:{repository}.git")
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
                        log.contains(&format!(
                            "kit=claude-model-b low profile={}",
                            profile.display()
                        )),
                        "{log}"
                    );
                }
            }
        }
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
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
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
    #[cfg(debug_assertions)]
    retry_work_card(FirstAttempt::LeaseCut);
    retry_work_card(FirstAttempt::StillRunning);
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
    tool(&rig.path("bin"), "gh", &format!("{REST}{OPENS_ONE}"));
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
# Stay live through retry checkout, but stop if the fixture goes away.
while [ ! -f "$HOME/retry-head" ]; do
    test -d "$HOME/first-attempt"
    kill -0 "$CM_TEST_RUNNER"
    sleep .05
done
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
    let trees = rig.path("trees.noindex/build");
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
    let trigger = rig.path("home/cutoff");
    let run = |cut: bool| {
        let mut command = rig.cmd(&api);
        command.env("CM_PATIENCE_SECONDS", "45");
        command.env("CM_TEST_RUNNER", std::process::id().to_string());
        if cut {
            command.env("CM_TEST_LEASE_CUTOFF", &trigger);
        }
        rig.run_with(command, "1")
    };
    let wait_for_worker = |runner: &mut Runner, marker: &str, release: &str| {
        let ready = rig.path(marker);
        let child = runner.0.as_mut().unwrap();
        let start = Instant::now();
        while !ready.try_exists().unwrap() {
            if let Some(status) = child.try_wait().unwrap() {
                panic!("loop exited ({status}) before {marker}");
            }
            if let Some(request) = requests(&api, release).first() {
                panic!("worker released before {marker}: {}", request.json());
            }
            // A detached worker can die without releasing while the loop stays live.
            assert!(
                start.elapsed() < Duration::from_secs(180),
                "worker never wrote {marker}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    };
    let cut = ending == FirstAttempt::LeaseCut;
    let mut runner = run(cut);
    if restart {
        // Only the first loop inherits the trigger. Cut after the worker has
        // made both commits and its uncommitted edits, with that loop stopped.
        wait_for_worker(&mut runner, "home/first-ready", "/claim-card-1/release");
        runner.stop();
        if cut {
            fs::write(&trigger, "").unwrap();
        }
        fs::write(rig.path("home/restarted"), "").unwrap();
        runner = run(false);
        wait_for_worker(&mut runner, "home/retry-head", "/second-claim/release");
    }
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
        rig.path("trees.noindex/build")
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
        sh(&new, &["config", "remote.origin.url"]),
        "git@github.com:o/r.git"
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
            (
                json!({"verdict": "accept", "findings": [], "blocked": null}),
                "result",
            )
        } else {
            (json!({"ask": "Clean retry"}), "asks")
        };
        let done = format!("/claim-retry/{route}");
        // A claim with no target works in the card files' repository.
        let (origin, base, file, text) = if kind == "bug" {
            let cards = rig.path("cards/work");
            (
                sh(&cards, &["config", "remote.origin.url"]),
                sh(&cards, &["rev-parse", "HEAD"]),
                "README",
                "card files",
            )
        } else {
            let made = "git@github.com:o/r.git".to_owned();
            (made, api.base.clone(), "source", "from the origin")
        };
        tool(
            &rig.path("bin"),
            "harness",
            &format!(
                r#"
set -eu
test -z "$(git branch --show-current)"
test "$(git config remote.origin.url)" = '{origin}'
if mkdir "$HOME/first-attempt" 2>/dev/null; then
    echo leftover > {file}
    touch untracked
    exit 1
fi
test "$(git rev-parse HEAD)" = {base}
test "$(cat {file})" = "{text}"
test ! -e untracked
test -z "$(git status --porcelain)"
{CODEX_COMMAND}
printf '%s' '{answer}' > .cm/result.json
"#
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
            if kind == "review"
                && let Some(card) = api.reviewed(req)
            {
                return card;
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
        let first = rig.path("trees.noindex/build").join(launch(0));
        assert_eq!(fs::read_to_string(first.join(file)).unwrap(), "leftover\n");
        assert!(first.join("untracked").exists());
    }
}

fn start_event(seq: u64, lane: &str, at: u64) -> Value {
    json!({"seq": seq, "at": at, "actor": "run", "verb": "start",
        "lane": lane, "launch": format!("old-{seq}")})
}

// Each pending start takes one card from the head of demand. An extra or missing
// event changes which cards the loop launches.
fn event_passes(rig: &Rig, passes: Vec<(usize, Value)>, queries: &[&str]) -> Vec<Value> {
    let service = rig.basic(vec![]);
    let count = passes.len();
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            let i = pass.get();
            pass.set(i + 1);
            let cards = ["one", "two", "three", "four"];
            let count = passes.get(i).map_or(0, |p| p.0);
            let row = lane("build", &cards[..count], 4, 0);
            return (200, json!({"lanes":[row]}).to_string());
        }
        if events_read(req)
            && let Some((_, page)) = passes.get(pass.get() - 1)
        {
            if page.is_null() {
                return (503, problem("store", "events unavailable"));
            }
            return (200, page.to_string());
        }
        service.answer(req)
    });
    let mut command = rig.cmd(&api);
    command.arg("--json").env("CM_TEST_EVERY_MS", "100");
    let runner = rig.run_with(command, "1");
    calls(&api, "/health", count);
    let (stdout, stderr) = text(&runner.stop());
    let reads = requests(&api, EVENTS);
    for (read, query) in reads[..queries.len()].iter().zip(queries) {
        assert_eq!(read.path, format!("{EVENTS}{query}"), "{stderr}");
    }
    stdout
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["card"].clone())
        .collect()
}

#[test]
fn event_pages_choose_the_same_work_as_full_reads() {
    for incremental in [true, false] {
        let rig = Rig::new();
        let mut entries = Vec::new();
        let mut passes = Vec::new();
        for (i, seq) in [3, 5, 7].into_iter().enumerate() {
            entries.push(start_event(seq, "build", rig.now));
            let (page, rows) = if incremental && i > 0 {
                ("after", &entries[i..])
            } else {
                ("all", &entries[..])
            };
            passes.push((i + 2, json!({"lineage":"a","page":page,"entries":rows})));
        }
        let cards = event_passes(
            &rig,
            passes,
            &["", "?after=3&lineage=a", "?after=5&lineage=a"],
        );
        assert_eq!(cards, ["two", "three", "four"]);
    }
}

#[test]
fn event_pages_survive_failure_and_replace_history_on_restore() {
    let rig = Rig::new();
    let start = |seq| start_event(seq, "build", rig.now);
    let passes = vec![
        (0, json!({"lineage":"a","page":"all","entries":[]})),
        (
            1,
            json!({"lineage":"a","page":"after","entries":[start(1)]}),
        ),
        (2, Value::Null),
        (1, json!({"lineage":"a","page":"after","entries":[]})),
        (
            3,
            json!({"lineage":"a","page":"after","entries":[start(1),start(2)]}),
        ),
        (2, json!({"lineage":"b","page":"all","entries":[start(1)]})),
        (1, json!({"lineage":"b","page":"after","entries":[]})),
    ];
    let a = "?after=1&lineage=a";
    let cards = event_passes(
        &rig,
        passes,
        &[
            "",
            "?after=0&lineage=a",
            a,
            a, // The retry reads the same page.
            a,
            a,
            "?after=2&lineage=a",
            "?after=1&lineage=b",
        ],
    );
    assert_eq!(cards, ["three", "two"]);
}

fn claim_event(
    seq: u64,
    lane: &str,
    at: u64,
    launch: &Value,
    card: &str,
    generation: u64,
) -> Value {
    json!({"seq": seq, "at": at, "actor": "test", "verb": "claim",
        "event": {"verb": "claim", "lane": lane, "launch": launch},
        "receipt": {"kind": "claimed", "card": card, "generation": generation}, "opened": []})
}

fn release_event(seq: u64, at: u64, card: &str, generation: u64) -> Value {
    json!({"seq": seq, "at": at, "actor": "test", "verb": "release",
        "event": {"verb": "release", "card": card, "generation": generation, "reason": "empty"},
        "receipt": {"kind": "released", "card": card}, "opened": []})
}

fn prior_start(events: &mut Vec<Value>, lane: &str, at: u64, card: &str, generation: u64) {
    let seq = events.len() as u64 + 1;
    let start = start_event(seq, lane, at);
    let claim = claim_event(seq + 1, lane, at + 1, &start["launch"], card, generation);
    events.extend([start, claim]);
}

fn wasted_start(events: &mut Vec<Value>, lane: &str, at: u64, generation: u64) {
    prior_start(events, lane, at, "old", generation);
    events.push(release_event(
        events.len() as u64 + 1,
        at + 2,
        "OLD",
        generation,
    ));
}

#[test]
fn capacity_pending_starts_and_wasted_starts_bound_launches() {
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
    wasted_start(&mut api.events, "hour", rig.now - 3600, 1);
    let mut generation = 2;
    for (name, count) in [("HOUR", 5), ("ceiling", 6), ("over", 7)] {
        for offset in 0..count {
            wasted_start(
                &mut api.events,
                name,
                rig.now - 120 + offset * 3,
                generation,
            );
            generation += 1;
        }
    }
    let began = rig.now;
    let api = StandIn::start(move |req, _| {
        let (status, body) = api.answer(req);
        if req.path == DEMAND && !api.starts.borrow().is_empty() {
            let mut demand: Value = serde_json::from_str(&body).unwrap();
            demand["lanes"]
                .as_array_mut()
                .unwrap()
                .retain(|lane| lane["lane"] != "room");
            return (status, demand.to_string());
        }
        if events_read(req) {
            // By the next snapshot the start on hour released its card.
            let launched = api.starts.borrow();
            if let Some(launch) = launched.get("hour").and_then(|ids| ids.first()) {
                let mut log: Value = serde_json::from_str(&body).unwrap();
                let events = log["entries"].as_array_mut().unwrap();
                let seq = events.len() as u64 + 1;
                events.extend([
                    json!({"seq": seq, "at": began, "actor": "run", "verb": "start",
                        "lane": "hour", "launch": launch}),
                    claim_event(seq + 1, "hour", began, &json!(launch), "card-2", 1),
                    release_event(seq + 2, began, "card-2", 1),
                ]);
                return (status, log.to_string());
            }
        }
        (status, body)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/asks", 2);
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 2);
    assert!(starts.iter().any(|r| r.path.ends_with("/room/starts")));
    assert!(starts.iter().any(|r| r.path.ends_with("/hour/starts")));
    let mut cards: Vec<_> = requests(&api, "/claims")
        .iter()
        .map(|req| req.json()["card"].as_str().unwrap().to_owned())
        .collect();
    cards.sort();
    assert_eq!(cards, ["card-1", "card-2"]);
    assert!(
        !stderr.contains("full held") && !stderr.contains("pending held"),
        "{stderr}"
    );
    for (lane, frees) in [
        ("ceiling", rig.now - 120 + 3600),
        ("over", rig.now - 117 + 3600),
    ] {
        let lines: Vec<_> = stderr
            .lines()
            .filter(|line| {
                line.contains(&format!("{lane} held (hourly ceiling 6 for wasted starts"))
            })
            .collect();
        assert_eq!(lines.len(), 1, "{stderr}");
        let frees = gauges::stamp(frees);
        assert!(lines[0].contains(&format!("frees by {frees}")), "{stderr}");
    }
}

#[test]
fn run_ceiling_is_reread_and_bounds_launches() {
    let rig = Rig::new();
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    rig.settings(&format!("{settings}\n[run]\nceiling = 0\n"));
    let mut api = rig.basic(vec![lane("build", &["card-1", "over-hour"], 2, 0)]);
    wasted_start(&mut api.events, "build", rig.now - 3600, 1);
    for generation in 2..=30 {
        wasted_start(
            &mut api.events,
            "build",
            rig.now - 180 + generation * 3,
            generation,
        );
    }
    let demands = Cell::new(0);
    let (release, held) = mpsc::channel();
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            demands.set(demands.get() + 1);
            if demands.get() > 2 {
                return (200, json!({"lanes": []}).to_string());
            }
        }
        if events_read(req) && demands.get() == 1 {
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
        stderr.contains("build held (fault: run.ceiling = 0 pauses starts)"),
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
            stderr.contains(
                "build held (fault: settings: settings.toml: line 17, column 11: run.ceiling"
            ),
            "{bad}: {stderr}"
        );
        assert!(!stderr.contains("private value"), "{stderr}");
        assert!(!stderr.contains("cm run: hold: "), "{stderr}");
    }
}

#[test]
fn missed_claims_file_a_fault_before_another_start() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["card-1"], 2, 0)]);
    api.demand["lanes"][0]["starts_unclaimed"] = json!(3);
    let filed = |seq: u64, age: u64, filing: Value| {
        json!({"seq": seq, "at": rig.now - age, "actor": "run", "verb": "file",
            "event": {"verb": "file", "filing": filing, "reason": "needs attention"},
            "opened": [format!("bug-{seq}")]})
    };
    api.events.extend([
        filed(2, 1800, json!({"kind": "fault", "lane": "build"})),
        start_event(3, "build", rig.now - 1200),
        filed(4, 1050, json!({"kind": "fault", "lane": "other"})),
        start_event(5, "build", rig.now - 900),
        filed(6, 750, json!({"kind": "hand", "card": "unrelated"})),
        start_event(7, "build", rig.now - 600),
    ]);
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert!(
        stderr.contains("build held (fault: 3 starts in a row on build made no claim"),
        "{stderr}"
    );
    assert!(requests(&api, "/starts").is_empty());
    logging::has(
        &stderr,
        &[" INFO ", "fault filed", r#"lane="build""#, r#"bug="bug-1""#],
    );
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
fn a_repaired_lane_starts_on_the_first_pass_with_the_old_miss_count() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["ready"], 2, 0)]);
    api.demand["lanes"][0]["starts_unclaimed"] = json!(3);
    for seq in 2..5 {
        api.events.push(start_event(seq, "build", rig.now - 7200));
    }
    api.events.push(
        json!({"seq": 5, "at": rig.now - 6000, "actor": "run", "verb": "file",
        "event": {"verb": "file", "filing": {"kind": "fault", "lane": "BUILD"},
            "reason": "an old fault"}, "opened": ["bug-fault"]}),
    );
    api.events
        .push(release_event(6, rig.now - 60, "unrelated", 1));
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{stderr}");
    assert_eq!(calls(&api, "/asks", 1).len(), 1);
    assert_eq!(requests(&api, "/claims")[0].json()["card"], "ready");
    assert!(requests(&api, "/faults").is_empty());
    assert!(!stderr.contains("old fault"), "{stderr}");
}

#[test]
fn a_ship_only_epoch_still_files_a_new_lane_fault() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("ship", &["gate-1"], 1, 0)]);
    for seq in 2..5 {
        api.events.push(start_event(seq, "ship", rig.now - 601));
    }
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/faults").len(), 1, "{stderr}");
    assert!(stderr.contains("ship held (fault: 3 starts in a row on ship"));
    assert!(requests(&api, "/starts").is_empty());
    assert!(requests(&api, "/stalls").is_empty());
}

#[test]
fn a_failed_fault_filing_keeps_all_newly_faulted_lanes_held_until_retry() {
    let rig = Rig::new();
    rig.configure(&[
        ("build", "codex-exec", "model-a", "high"),
        ("other", "codex-exec", "model-a", "high"),
    ]);
    let mut api = rig.basic(vec![
        lane("build", &["first"], 1, 0),
        lane("other", &["second"], 1, 0),
    ]);
    api.events[0]["at"] = json!(rig.now - 2 * 86400);
    for lane in ["build", "other"] {
        for _ in 0..3 {
            api.events.push(start_event(
                api.events.len() as u64 + 1,
                lane,
                rig.now - 601,
            ));
        }
    }
    let failed = Cell::new(false);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/build/faults") && !failed.replace(true) {
            return (503, problem("store", "fault filing failed"));
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/build/faults").len(), 2, "{stderr}");
    assert_eq!(requests(&api, "/other/faults").len(), 1, "{stderr}");
    assert!(requests(&api, "/starts").is_empty(), "{stderr}");
    // Both filings were unconfirmed on the first pass and confirmed on retry.
    let stalls = requests(&api, "/stalls");
    assert_eq!(stalls.len(), 2, "{stderr}");
    assert_eq!(stalls[0].json()["card"], "first");
    assert_eq!(stalls[1].json()["card"], "second");
    assert!(stderr.contains("fault filing failed"), "{stderr}");
    assert_eq!(stderr.matches("other held (fault:").count(), 1, "{stderr}");
}

#[test]
fn each_bad_lane_names_its_reason_and_the_good_lane_starts() {
    let rig = Rig::new();
    rig.configure(&[
        ("unsupported", "claude-cli", "model-a", "high"),
        ("uncommanded", "claude-print", "claude-model-a", "high"),
        ("build", "codex-exec", "model-a", "high"),
    ]);
    create(&rig.path("home/.claude-example"));
    rig.settings(
        &[
            "[harnesses]\ncodex-exec = [\"harness\", \"{model}\", \"{effort}\"]\nclaude-cli = [\"harness\"]\n".to_owned(),
            PRICES.to_owned(),
            rig.lane_settings("unsupported", ""),
            rig.lane_settings("uncommanded", ""),
            rig.lane_settings("build", ""),
        ]
        .concat(),
    );
    let api = rig
        .basic(vec![
            lane("unlisted", &["unlisted-card"], 1, 0),
            lane("unsupported", &["unsupported-card"], 1, 0),
            lane("uncommanded", &["uncommanded-card"], 1, 0),
            lane("build", &["card-1"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let out = runner.stop();
    let stderr = text(&out).1;
    for diagnosis in [
        "unlisted held (fault: no model row in the lane table",
        "unsupported held (fault: unsupported harness claude-cli",
        "uncommanded held (fault: harness claude-print has no command",
    ] {
        assert!(stderr.contains(diagnosis), "{diagnosis}: {stderr}");
    }
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    assert!(starts[0].path.ends_with("/build/starts"));
}

/// Adds `lane` to the table as a script's.
fn script_lane(rig: &Rig, lane: &str) {
    let mut table = fs::read_to_string(rig.path(LANES)).unwrap();
    table.push_str(&format!(
        r#"
[[lanes]]
worker = "script"
kit = false
limits = {{ capacity = 1, lease = 3600, attempts = 3 }}
lane = {{ name = "{lane}", asks = 0, preflight = false, after = [], adopts = false }}
"#
    ));
    fs::write(rig.path(LANES), table).unwrap();
}

/// A check judged on a script lane the loop doesn't run is that lane's fault, saying what to
/// change, and the lane beside it starts.
#[test]
fn a_second_script_lane_is_its_own_fault_and_the_others_start() {
    let rig = Rig::new();
    script_lane(&rig, "gates");
    let api = rig
        .basic(vec![
            lane("gates", &["card-2~check~1"], 1, 0),
            lane("build", &["card-1"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    let fault = "gates held (fault: a script judges this lane, and the loop runs only the script lane ship: name ship as the lane of its gates";
    assert!(stderr.contains(fault), "{stderr}");
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    assert!(starts[0].path.ends_with("/build/starts"));
}

/// One lane's first engine has no price and another's `also` engine has none. Each is a fault
/// for its lane alone, until the row is there.
#[test]
fn a_model_lane_waits_for_a_price_for_each_of_its_kits_models() {
    let rig = Rig::new();
    let kits = [
        ("first", "codex-exec", "model-x", "high"),
        ("second", "codex-exec", "model-a", "high"),
        ("build", "codex-exec", "model-a", "high"),
    ];
    rig.configure(&kits);
    let table = fs::read_to_string(rig.path(LANES)).unwrap();
    let (head, second) = table.split_once("[[lanes]]").unwrap();
    let mut rows: Vec<String> = second.split("[[lanes]]").map(str::to_owned).collect();
    rows[1] = rows[1].replace(
        r#"effort = "high","#,
        r#"effort = "high", also = [{ harness = "claude-print", model = "claude-model-x", effort = "low" }, { harness = "claude-print", model = "claude-model-x", effort = "high" }],"#,
    );
    let table = format!("{head}[[lanes]]{}", rows.join("[[lanes]]"));
    assert!(table.contains("claude-model-x"), "{table}");
    fs::write(rig.path(LANES), table).unwrap();
    create(&rig.path("home/.claude-other"));
    let state = rig.basic(vec![
        lane("first", &["first-card"], 1, 0),
        lane("second", &["second-card"], 1, 0),
        lane("build", &["card-1"], 1, 0),
    ]);
    let api = StandIn::start(move |req, _| {
        // Only the lane of several engines has its card read.
        if req.path.ends_with("/cards/second-card") {
            return engines::view("second-card", None);
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/build/starts", 1);
    calls(&api, "/health", 2);
    let started: Vec<String> = requests(&api, "/starts")
        .into_iter()
        .map(|req| req.path)
        .collect();
    assert_eq!(started.len(), 1, "{started:?}");
    let settings = fs::read_to_string(rig.path("settings.toml")).unwrap();
    let price = "{ input = 2, cached_input = 0.5, cache_write = 3, output = 8 }";
    rig.settings(&settings.replace(
        "[prices]\n",
        &format!("[prices]\nmodel-x = {price}\nclaude-model-x = {price}\n"),
    ));
    calls(&api, "/first/starts", 1);
    calls(&api, "/second/starts", 1);
    let stderr = text(&runner.stop()).1;
    for held in [
        "first held (fault: model model-x has no [prices] row)",
        "second held (fault: model claude-model-x has no [prices] row)",
    ] {
        assert_eq!(stderr.matches(held).count(), 1, "{held}: {stderr}");
    }
    assert!(!stderr.contains("build held"), "{stderr}");
}

#[test]
fn a_pass_refuses_a_lane_table_that_names_a_model_alias() {
    let rig = Rig::new();
    create(&rig.path("home/.claude-account"));
    rig.settings(
        &[
            default_harnesses(),
            "opus = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }\n".to_owned(),
            rig.lane_settings("build", ""),
        ]
        .concat(),
    );
    rig.lane_table(&[("build", "claude-print", "opus", "high")], &[]);
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 2);
    let stderr = text(&runner.stop()).1;
    assert!(
        stderr.contains("lanes: lane row 1 (build): model opus is not a full Claude model ID"),
        "{stderr}"
    );
    assert!(requests(&api, "/starts").is_empty(), "{stderr}");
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
            PRICES.to_owned(),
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
fn the_first_pass_mints_work_for_models_and_ship_before_the_worker_claims() {
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;

    let rig = Rig::new();
    rig.lane_table(
        &[
            ("new", "codex-exec", "model-a", "high"),
            ("run", "codex-exec", "model-a", "high"),
            ("idle", "codex-exec", "model-b", "low"),
            ("DiSpUtEs", "codex-exec", "model-b", "low"),
            ("MaC", "codex-exec", "model-b", "low"),
            ("AdMiN", "codex-exec", "model-b", "low"),
            ("shared", "codex-exec", "model-b", "low"),
        ],
        &[],
    );
    rig.settings(&(default_harnesses() + &rig.lane_settings("new", "")));
    let mut table = fs::read_to_string(rig.path(LANES)).unwrap();
    for (name, worker) in [
        ("ship", "script"),
        ("other", "script"),
        ("human", "person"),
        ("Shared", "person"),
    ] {
        table.push_str(&format!(
            r#"
[[lanes]]
worker = "{worker}"
kit = false
lane = {{ name = "{name}", asks = 0, preflight = false, after = [], adopts = false }}
"#
        ));
        if worker == "script" {
            table.push_str("limits = { capacity = 1, lease = 3600, attempts = 3 }\n");
        }
    }
    fs::write(rig.path(LANES), &table).unwrap();
    let api = rig.basic(vec![lane("new", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, DEMAND, 1);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let dir = rig.path("tokens/demo");
    for name in ["new", "idle", "ship", "run"] {
        let path = dir.join(format!("{name}.jwt"));
        assert!(path.is_file(), "missing {name} token at first demand");
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        let token = fs::read_to_string(path).unwrap();
        let body = URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap();
        let claims: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(claims["scopes"], crate::common::scopes("work"));
        assert_eq!(claims["epoch"], "demo");
        assert_eq!(claims["lane"], name);
        assert_eq!(claims["sub"], if name == "run" { "lane-run" } else { name });
        assert!((rig.now + 86_400..=now + 86_400).contains(&claims["exp"].as_u64().unwrap()));
    }
    for name in ["DiSpUtEs", "MaC", "AdMiN", "human", "shared", "other"] {
        assert!(!dir.join(format!("{name}.jwt")).exists(), "{name}");
    }
    calls(&api, "/asks", 1);
    runner.stop();
    assert_eq!(requests(&api, DEMAND).len(), 1);
    let claims = requests(&api, "/new/claims");
    assert_eq!(claims.len(), 1);
    let token = fs::read_to_string(dir.join("new.jwt")).unwrap();
    assert!(claims[0].header("authorization") == Some(&format!("Bearer {token}")));
    rig.assert_worker(&claims[0], "new", "card-1", "model-a high", "none");

    common::token(&rig.path("tokens"), "demo", "work", Some("shared"));
    let person = fs::read(dir.join("shared.jwt")).unwrap();
    // On restart the ship script now shares its ID with a person.
    let existing = fs::metadata(dir.join("new.jwt")).unwrap().ino();
    fs::remove_file(dir.join("idle.jwt")).unwrap();
    fs::remove_file(dir.join("ship.jwt")).unwrap();
    fs::write(rig.path(LANES), table.replace("human", "SHIP")).unwrap();
    let api = rig.basic(vec![]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, DEMAND, 1);
    runner.stop();
    assert!(fs::read(dir.join("shared.jwt")).unwrap() == person);
    assert!(dir.join("idle.jwt").is_file());
    assert!(!dir.join("ship.jwt").exists());
    assert_eq!(fs::metadata(dir.join("new.jwt")).unwrap().ino(), existing);
}

#[test]
fn renewal_precedes_demand_and_a_due_admin_is_left_as_it_is() {
    for admin in [false, true] {
        let rig = Rig::new();
        rig.lane_table(
            &[
                ("build", "codex-exec", "model-a", "high"),
                ("idle", "codex-exec", "model-b", "low"),
            ],
            &[],
        );
        for (scope, lifetime) in [("loop", "330m"), ("reader", "7h")] {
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
                    "--template",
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
                        path.ends_with("@read.jwt") || path.ends_with("@admin.jwt"),
                        "unexpected renewal state for {path:?}"
                    );
                    if path.ends_with("@run.jwt") {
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
        assert!(rig.path("tokens/demo/idle.jwt").is_file());
        let mut lines = run_lines(&stderr);
        pass_time(lines.next().unwrap());
        assert_eq!(lines.next(), None, "{stderr}");
    }
}

#[test]
fn status_keeps_the_last_good_demand_read_across_failures_and_restart() {
    let rig = Rig::new();
    // Spend reads succeed even when demand is down.
    spend::limit(&rig, "100");
    let state = rig.basic(vec![]);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            return (503, problem("store", "demand is down"));
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    let first = rig.status();
    assert_eq!(first["epoch"], "demo");
    assert!(first["demand_at"].is_null());
    runner.stop();

    let up = rig.basic(vec![]).serve();
    let runner = rig.run(&up, "1");
    let at = until(|| rig.status()["demand_at"].as_u64());
    assert!(at >= rig.now);
    until(|| (rig.status()["demand_at"].as_u64()? > at).then_some(()));
    runner.stop();
    let good = rig.status();
    let runner = rig.run(&api, "1");
    calls(&api, DEMAND, 3);
    runner.stop();
    assert_eq!(rig.status()["demand_at"], good["demand_at"]);
}

#[test]
fn a_failed_duty_keeps_the_daily_copy_and_later_passes_running() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["card-1"], 0, 0)]);
    api.events[0]["at"] = json!(rig.now - 90_000);
    api.copy_age = None;
    let demands = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND && demands.get() < 2 {
            demands.set(demands.get() + 1);
            return (503, problem("store", "demand is down"));
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    // The next pass can reach stalls while the facts report is still in flight.
    let (facts, duties) = wait_for("the facts report and stalls", || {
        let (facts, duties): (Vec<_>, Vec<_>) = api
            .requests()
            .into_iter()
            .partition(|req| req.path == FACTS);
        let stalled = duties.iter().any(|req| req.path.ends_with("/stalls"));
        (facts.len() >= 2 && stalled).then_some((facts, duties))
    });
    assert_eq!(facts[0].method, "GET");
    assert_eq!(facts[1].method, "PUT");
    assert_eq!(facts[1].json()["pass"], 1);
    let out = runner.stop();
    let paths: Vec<_> = duties.into_iter().take(7).map(|req| req.path).collect();
    assert_eq!(
        paths,
        [
            DEMAND,
            DEMAND,
            "/health",
            "/v1/copies",
            ARCHIVE,
            LOOP,
            DEMAND
        ]
    );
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
    let release_loop = api.hold(1, |req| req.method == "PUT" && req.path == LOOP);
    let runner = rig.run(&api, "5");
    calls(&api, DEMAND, 1);
    thread::sleep(Duration::from_millis(5100));
    release.send(()).unwrap();
    // The pass waits for the loop PUT, then reports facts in the background.
    assert_eq!(calls(&api, LOOP, 1)[0].method, "PUT");
    assert_eq!(requests(&api, DEMAND).len(), 1);
    let released = Instant::now();
    release_loop.send(()).unwrap();
    let second = began.recv_timeout(WAIT).unwrap();
    let out = runner.stop();
    let (stdout, stderr) = text(&out);
    assert!(!stdout.contains(PASS_LINE), "{stdout}");
    let passes: Vec<_> = run_lines(&stderr)
        .filter(|line| line.starts_with(PASS_LINE))
        .collect();
    assert_eq!(passes.len(), 2, "{stderr}");
    assert!(pass_time(passes[1]) >= pass_time(passes[0]) + 5, "{stderr}");
    let gap = second
        .checked_duration_since(released)
        .expect("second demand arrived before the loop reply was released");
    assert!(gap < Duration::from_secs(4), "gap between passes: {gap:?}");
    let paths: Vec<_> = api
        .requests()
        .into_iter()
        .map(|req| req.path.split('?').next().unwrap().to_owned())
        .filter(|path| path != FACTS)
        .collect();
    assert_eq!(
        &paths[..8],
        [
            DEMAND,
            EVENTS,
            UNREGISTERED,
            "/health",
            "/v1/copies",
            ARCHIVE,
            LOOP,
            DEMAND
        ]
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
    let lines: Vec<_> = run_lines(&stderr).collect();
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
    assert_eq!(api.requests().len(), 2);
    assert_eq!(api.requests()[0].path, EVENTS);
    assert_eq!(api.requests()[1].path, DEMAND);
}

#[test]
fn interrupt_during_events_reports_the_read_failure_before_exiting() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if events_read(req) && req.path.contains('?') {
            return (503, problem("store", "events unavailable"));
        }
        api.answer(req)
    });
    let release = api.hold(2, events_read);
    let runner = rig.run(&api, "60");
    calls(&api, EVENTS, 2);
    runner.interrupt();
    release.send(()).unwrap();
    let out = runner.finish();
    let (_, stderr) = text(&out);
    let mut lines = run_lines(&stderr);
    pass_time(lines.next().unwrap());
    assert_eq!(
        lines.collect::<Vec<_>>(),
        ["cm run: events: the API failed: store: events unavailable. Skipping starts"]
    );
    assert_eq!(stderr.matches("pass ended").count(), 1, "{stderr}");
    assert_eq!(requests(&api, EVENTS).len(), 3);
    assert_eq!(api.requests().len(), 4);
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
    assert!(!rig.path("trees.noindex/build").is_dir());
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
    assert_eq!(api.admissions().len(), 1);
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
    let (api, out) = interrupt_pending_start_with(
        &rig,
        StartReply::Lost,
        |api| {
            let mut command = rig.cmd(api);
            command.env("RUST_LOG", "cm=debug");
            command
        },
        || {},
    );
    let starts = requests(&api, "/starts");
    let launch = starts[0].json()["launch"].as_str().unwrap().to_owned();
    let (stdout, stderr) = text(&out);
    assert_eq!(starts.len(), 1);
    assert_eq!(
        fs::read_to_string(rig.path("recorded-start")).unwrap(),
        launch
    );
    assert!(requests(&api, "/claims").is_empty());
    assert!(stdout.is_empty() && !rig.path("trees.noindex").exists());
    logging::has(&stderr, &[" INFO ", "sending again in 1s", &launch]);
    logging::has(
        &stderr,
        &[
            " DEBUG ",
            "API call",
            "method=POST",
            r#"status="no response""#,
            &launch,
        ],
    );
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
    assert!(stdout.is_empty() && !rig.path("trees.noindex").exists());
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
    assert!(stdout.is_empty() && !rig.path("trees.noindex").exists());
    assert!(stderr.contains(&format!(
        "confirmed launch other on lane build, expected {launch}"
    )));
}

#[test]
fn interrupt_logs_the_confirmed_launch_if_cm_work_cannot_spawn() {
    let rig = Rig::new();
    // The loop starts workers from its own copy, whatever becomes of the file it was run from.
    let kept = rig.path("state/cm/demo/loops/0/a/cm");
    let (api, out) = interrupt_pending_start_with(
        &rig,
        StartReply::Started,
        |api| rig.cmd(api),
        || fs::remove_file(&kept).unwrap(),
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
    assert!(!rig.path(&format!("trees.noindex/build/{launch}")).exists());
}

#[test]
fn interrupt_at_start_still_lets_the_worker_claim_and_ask_once() {
    let rig = Rig::new();
    let api = rig.basic(vec![lane("build", &["one"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    // Interrupt as soon as the start arrives, even if the worker has
    // not left the loop's process group yet.
    calls(&api, "/build/starts", 1);
    runner.stop();
    assert_eq!(calls(&api, "/claim-one/asks", 1).len(), 1);
    let starts = requests(&api, "/starts");
    let claims = requests(&api, "/claims");
    assert_eq!(starts.len(), 1);
    assert_eq!(claims.len(), 1);
    assert_eq!(claims[0].json()["launch"], starts[0].json()["launch"]);
    assert_eq!(claims[0].json()["card"], "one");
}

#[test]
fn a_running_cm_work_survives_an_interrupt_to_the_loop_group() {
    let rig = Rig::new();
    fs::write(rig.path("home/hold-worker"), b"").unwrap();
    let api = rig.basic(vec![lane("build", &["card-1"], 1, 0)]).serve();
    let runner = rig.run(&api, "60");
    let claims = calls(&api, "/claims", 1);
    let launch = claims[0].json()["launch"].as_str().unwrap().to_owned();
    let ready = rig.path(&format!("trees.noindex/build/{launch}/worker-ready"));
    until(|| ready.exists().then_some(()));
    runner.stop();
    assert!(requests(&api, "/asks").is_empty());
    fs::write(rig.path("home/let-worker-finish"), b"").unwrap();
    calls(&api, "/asks", 1);
    assert_eq!(requests(&api, "/starts").len(), 1);
}

#[test]
fn once_refuses_check_before_any_request() {
    let rig = Rig::new();
    let mut api = rig.basic(Vec::new());
    api.copy_age = None;
    let api = api.serve();
    let usage = "cm run --loop --key <KEY> [--check]";
    for once in [
        &["--once", "--key", "missing"][..],
        &["--once", "--key", "missing", "--no-ship"],
        &["--once", "--key", "missing", "--worktree", "work"],
        &["--once", "--key", "missing", "--checkout", "work"],
        &["--once"],
    ] {
        for args in [[once, &["--check"]].concat(), [&["--check"], once].concat()] {
            let out = rig.cmd(&api).arg("run").args(&args).output().unwrap();
            let err = text(&out).1;
            assert_eq!(out.status.code(), Some(2), "{args:?} {:?}", text(&out));
            assert!(err.contains(usage), "{args:?} {err}");
            assert!(api.requests().is_empty(), "{args:?}");
        }
    }
    let help = rig.cmd(&api).args(["run", "--help"]).output().unwrap();
    assert!(help.status.success() && text(&help).0.contains(usage));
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
        LANES,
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
        (vec!["--loop"], "--key"),
        (vec!["--once", "--refresh-from-brew"], "--loop"),
        (
            vec!["--once", "--card", "A"],
            "unexpected argument '--card'",
        ),
        (
            vec!["--loop", "--key", "k", "--card", "A"],
            "unexpected argument '--card'",
        ),
        (
            vec!["--loop", "--key", "k", "--reload-from", "d"],
            "unexpected argument '--reload-from'",
        ),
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
        "--card <CARD>",
        "--refresh-from-brew",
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
    assert!(!help.contains("--reload-from"), "{help}");
    for detail in ["provider-wide order", "cm quota set"] {
        assert!(help.contains(detail), "{detail}: {help}");
    }
    assert!(api.requests().is_empty());
}

#[test]
fn ten_reported_starts_leave_room_for_a_new_card() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["next"], 1, 0)]);
    for generation in 1..=10 {
        let at = rig.now - 300 + 10 * generation;
        let card = if generation == 1 { "same" } else { "reported" };
        prior_start(&mut api.events, "BUILD", at, card, generation);
        let event = match generation % 4 {
            0 => json!({"verb": "verdict", "card": card, "generation": generation,
                "verdict": "fix", "findings": []}),
            1 => {
                json!({"verb": "ask", "card": card, "generation": generation, "reason": "needs owner"})
            }
            _ => {
                let mut submit = json!({"verb": "submit", "card": card, "generation": generation,
                    "revision": {"kind": "commit", "commit": api.base}, "adopts": []});
                if generation % 4 == 2 {
                    submit["result"] = json!("resume");
                }
                submit
            }
        };
        api.events
            .push(json!({"seq": api.events.len() + 1, "at": at + 2,
            "actor": "worker", "verb": event["verb"], "event": event, "opened": []}));
    }
    let api = api.serve();
    let once = rig
        .cmd(&api)
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    assert!(
        once.status.success() && text(&once).0.contains("build: start 0"),
        "{:?}",
        text(&once)
    );
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 2);
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert_eq!(
        calls(&api, "/asks", 1)[0].json()["reason"],
        "test worker finished"
    );
    runner.stop();
    assert_eq!(requests(&api, "/claims")[0].json()["card"], "next");
}

#[test]
fn an_accepted_review_leaves_room_for_the_next_card() {
    let rig = Rig::new();
    rig.settings(&(default_harnesses() + &rig.lane_settings("build", "ceiling = 1")));
    let mut api = rig.basic(vec![lane("build", &["next"], 1, 0)]);
    let review = "work~review~1";
    prior_start(&mut api.events, "build", rig.now - 62, review, 1);
    api.events.push(
        json!({"seq": 4, "at": rig.now - 60, "actor": "worker", "verb": "verdict",
        "event": {"verb": "verdict", "card": review, "generation": 1,
            "verdict": "accept", "findings": []}, "opened": []}),
    );
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/starts").len(), 1, "{stderr}");
    calls(&api, "/claim-next/asks", 1);
}

#[test]
fn a_two_start_ceiling_reserves_slots_and_reloads_on_the_next_pass() {
    let rig = Rig::new();
    let settings = |ceiling| {
        default_harnesses() + &rig.lane_settings("build", &format!("ceiling = {ceiling}"))
    };
    rig.settings(&settings(2));
    tool(
        &rig.path("bin"),
        "harness",
        "cat > /dev/null\nprintf '{}\\n' > .cm/result.json",
    );
    let api = rig.basic(vec![lane("build", &["one", "two", "three"], 3, 0)]);
    let at = rig.now;
    let log = RefCell::new(api.events.clone());
    let released = Cell::new(0);
    let confirmed_pass = Cell::new(false);
    let (observed, pass) = mpsc::sync_channel(1);
    let api = StandIn::start(move |req, _| {
        if events_read(req) {
            confirmed_pass.set(released.get() >= 2);
            return (
                200,
                json!({"lineage": "l-1", "page": "all", "entries": log.borrow().as_slice()})
                    .to_string(),
            );
        }
        let body = api.answer(req);
        let mut log = log.borrow_mut();
        let seq = log.len() as u64 + 1;
        if req.path.ends_with("/starts") {
            let mut start = start_event(seq, "build", at);
            start["launch"] = req.json()["launch"].clone();
            log.push(start);
        } else if req.path.ends_with("/claims") {
            let body = req.json();
            let card = body["card"].as_str().unwrap();
            log.push(claim_event(seq, "build", at + 1, &body["launch"], card, 1));
        } else if req.path.ends_with("/release") {
            let card = req
                .path
                .split('/')
                .nth(5)
                .unwrap()
                .strip_prefix("claim-")
                .unwrap();
            log.push(release_event(seq, at + 2, card, 1));
            released.set(released.get() + 1);
        } else if req.path == "/health" && confirmed_pass.get() {
            let _receiver_may_have_finished = observed.try_send(());
        }
        body
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    assert_eq!(requests(&api, "/starts").len(), 2);
    calls(&api, "/release", 2);
    pass.recv_timeout(WAIT).unwrap();
    assert_eq!(requests(&api, "/starts").len(), 2);
    rig.settings(&settings(3));
    calls(&api, "/release", 3);
    let stderr = text(&runner.stop()).1;
    assert!(
        stderr.contains("ceiling 2 for wasted starts, frees by"),
        "{stderr}"
    );
    assert_eq!(requests(&api, "/starts").len(), 3);
    assert!(
        requests(&api, "/claims")
            .iter()
            .any(|req| req.json()["card"] == "three")
    );
}

#[test]
fn a_malformed_ceiling_holds_just_its_lane_until_repaired() {
    for value in ["ceiling =", "ceiling 2", "ceiling: 2"] {
        let rig = Rig::new();
        rig.configure(&[
            ("build", "codex-exec", "model-a", "high"),
            ("other", "codex-exec", "model-a", "high"),
        ]);
        let settings = |value| {
            default_harnesses()
                + &rig.lane_settings("build", value)
                + &rig.lane_settings("other", "")
        };
        rig.settings(&settings(value));
        let api = rig
            .basic(vec![
                lane("build", &["held"], 1, 0),
                lane("other", &["ready"], 1, 0),
            ])
            .serve();
        let runner = rig.run(&api, "1");
        calls(&api, "/asks", 1);
        let starts = requests(&api, "/starts");
        assert_eq!(starts.len(), 1);
        assert!(starts[0].path.ends_with("/other/starts"));
        rig.settings(&settings("ceiling = 2"));
        calls(&api, "/asks", 2);
        let stderr = text(&runner.stop()).1;
        assert!(
            stderr.contains("build held (fault: ceiling on line"),
            "{stderr}"
        );
        assert!(requests(&api, "/starts")[1].path.ends_with("/build/starts"));
    }
}

#[test]
fn a_claim_between_reads_takes_its_own_slot_in_both_modes() {
    for (cards, room, pending, other_pending) in [
        (&["one", "two"][..], 2, 1, false),
        (&["one", "extra", "two"], 2, 1, false),
        (&["two", "one", "extra"], 2, 0, false),
        // Demand already reflects the active claim. Do not charge it twice.
        (&["one", "extra"], 1, 0, false),
        // One pending start still needs the first unreserved card.
        (&["two", "other", "one", "extra"], 3, 2, true),
    ] {
        let rig = Rig::new();
        let mut api = rig.basic(vec![lane("build", cards, room, pending)]);
        prior_start(&mut api.events, "BUILD", rig.now - 10, "TWO", 2);
        api.events.push(release_event(4, rig.now, "two", 1));
        if other_pending {
            api.events.push(start_event(5, "build", rig.now));
        }
        check_selection_in_both_modes(&rig, api, "one");
    }
}

#[test]
fn a_restore_ends_only_the_claims_already_working_in_both_modes() {
    for reclaimed in [false, true] {
        let rig = Rig::new();
        let cards = if reclaimed {
            &["one", "two"][..]
        } else {
            &["two"]
        };
        let mut api = rig.basic(vec![lane("build", cards, 2, 0)]);
        prior_start(&mut api.events, "build", rig.now - 20, "two", 1);
        if reclaimed {
            prior_start(&mut api.events, "build", rig.now - 18, "one", 1);
        }
        api.events.push(json!({
            "seq": api.events.len() + 1, "at": rig.now - 10, "actor": "test", "verb": "restore",
            "event": {"verb": "restore"}, "receipt": {"kind": "restored"}, "opened": []
        }));
        if reclaimed {
            prior_start(&mut api.events, "build", rig.now - 5, "one", 2);
        }
        check_selection_in_both_modes(&rig, api, "two");
    }
}

fn check_selection_in_both_modes(rig: &Rig, api: Api, expected: &str) {
    let api = api.serve();
    let once = rig
        .cmd(&api)
        .args(["run", "--once", "--no-ship"])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&once);
    assert!(once.status.success(), "{stderr}");
    assert_eq!(requests(&api, EVENTS)[0].path, EVENTS);
    assert!(requests(&api, "/starts").is_empty());

    let runner = rig.run(&api, "60");
    calls(&api, "/health", 2);
    runner.stop();
    assert_eq!(
        (stdout.trim(), requests(&api, "/starts").len()),
        (format!("build: start 1 for {expected}").as_str(), 1)
    );
    calls(&api, "/asks", 1);
    assert_eq!(requests(&api, "/claims")[0].json()["card"], expected);
}

#[test]
fn an_unrecorded_retry_cannot_take_a_claimed_starts_pending_slot() {
    unrecorded_retry(StartReply::Refused);
}

#[test]
fn an_exhausted_retry_cannot_take_a_claimed_starts_pending_slot() {
    unrecorded_retry(StartReply::Retry);
}

fn unrecorded_retry(reply: StartReply) {
    let rig = Rig::new();
    let at = rig.now;
    let api = rig.basic(vec![]);
    let passes = Cell::new(0);
    let attempted = Cell::new(false);
    let confirmed = RefCell::new(None);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            passes.set(passes.get() + 1);
            let lanes = match passes.get() {
                1 => vec![lane("build", &["other"], 2, 0)],
                2 => vec![lane("build", &["two"], 2, 0)],
                3 => vec![lane("build", &["one", "two"], 2, 1)],
                _ => vec![],
            };
            return (200, json!({"lanes": lanes}).to_string());
        }
        if req.path.ends_with("/starts") {
            if passes.get() == 1 {
                if attempted.replace(true) && matches!(reply, StartReply::Refused) {
                    return (409, problem("nothing_claimable", "retry refused"));
                }
                return (503, problem("store", "start unavailable"));
            }
            if passes.get() == 2 {
                confirmed.replace(Some(req.json()["launch"].clone()));
            }
        }
        if events_read(req)
            && let Some(launch) = confirmed.borrow().as_ref()
        {
            let mut start = start_event(2, "build", at);
            start["launch"] = launch.clone();
            let entries = [start, claim_event(3, "build", at, launch, "two", 1)];
            return (
                200,
                json!({"lineage": "l-1", "page": "all", "entries": entries}).to_string(),
            );
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 3);
    runner.stop();
    let starts = requests(&api, "/starts");
    assert_eq!(starts[0].json(), starts[1].json());
    let launches: BTreeSet<_> = starts
        .iter()
        .map(|r| r.json()["launch"].to_string())
        .collect();
    assert_eq!(launches.len(), 3);
    calls(&api, "/asks", 2);
    let claims: BTreeSet<_> = requests(&api, "/claims")
        .iter()
        .map(|r| r.json()["card"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(claims, BTreeSet::from(["one".to_owned(), "two".to_owned()]));
}

#[test]
fn a_retried_start_claims_between_reads_and_can_be_released() {
    for released in [false, true] {
        let rig = Rig::new();
        let at = rig.now;
        let api = rig.basic(vec![]);
        let passes = Cell::new(0);
        let first = RefCell::new(None);
        let api = StandIn::start(move |req, _| {
            if req.path == DEMAND {
                passes.set(passes.get() + 1);
                let lanes = match passes.get() {
                    1 => vec![lane("build", &["two"], 2, 0)],
                    2 => vec![lane("build", &["one", "two"], 2, 1)],
                    _ => vec![],
                };
                return (200, json!({"lanes": lanes}).to_string());
            }
            if req.path.ends_with("/starts") && first.borrow().is_none() {
                first.replace(Some(req.json()["launch"].clone()));
                return (503, problem("store", "start reply lost"));
            }
            if events_read(req)
                && let Some(launch) = first.borrow().as_ref()
            {
                let mut start = start_event(2, "build", at);
                start["launch"] = launch.clone();
                let mut entries = vec![start, claim_event(3, "build", at, launch, "two", 1)];
                if released {
                    entries.push(release_event(4, at, "two", 1));
                }
                return (
                    200,
                    json!({"lineage": "l-1", "page": "all", "entries": entries}).to_string(),
                );
            }
            api.answer(req)
        });
        let runner = rig.run(&api, "1");
        calls(&api, "/health", 2);
        runner.stop();
        let starts = requests(&api, "/starts");
        let expected = if released { 3 } else { 2 };
        assert_eq!(starts.len(), expected + 1);
        assert_eq!(starts[0].json(), starts[1].json());
        let launches: BTreeSet<_> = starts
            .iter()
            .map(|r| r.json()["launch"].to_string())
            .collect();
        assert_eq!(launches.len(), expected);
        calls(&api, "/asks", expected);
        let claims: BTreeMap<_, _> = requests(&api, "/claims")
            .iter()
            .map(|r| (r.json()["launch"].to_string(), r.json()["card"].clone()))
            .collect();
        assert_eq!(claims.len(), expected);
        assert_eq!(claims[&starts[0].json()["launch"].to_string()], "two");
        assert_eq!(claims.values().filter(|card| *card == "one").count(), 1);
        assert_eq!(
            claims.values().filter(|card| *card == "two").count(),
            expected - 1
        );
    }
}

#[derive(Clone, Copy)]
enum NextPass {
    Reordered,
    MissingStart,
    MissingAfterRelease,
    Restarted,
    RestartedWithoutTarget,
    RestartedAfterRelease,
    Expired,
}

#[test]
fn an_unclaimed_launch_reserves_its_card_when_demand_reorders() {
    reordered_demand("two", "one", NextPass::Reordered, "one");
    reordered_demand("one", "two", NextPass::Reordered, "two");
    reordered_demand("one", "two", NextPass::MissingStart, "two");
    reordered_demand("one", "two", NextPass::Restarted, "two");
    reordered_demand("one", "two", NextPass::RestartedWithoutTarget, "one");
    reordered_demand("one", "two", NextPass::Expired, "one");
}

#[test]
fn an_earlier_release_cannot_take_a_remembered_pending_slot() {
    reordered_demand("two", "one", NextPass::MissingAfterRelease, "one");
}

#[test]
fn an_earlier_release_preserves_demand_order_after_restart() {
    reordered_demand("one", "two", NextPass::RestartedAfterRelease, "two");
}

#[test]
fn an_earlier_release_preserves_unidentified_pending_slots_in_both_modes() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["one", "two"], 2, 1)]);
    prior_start(&mut api.events, "build", rig.now - 10, "two", 1);
    api.events.push(release_event(4, rig.now - 5, "two", 1));
    check_selection_in_both_modes(&rig, api, "two");
}

fn reordered_demand(first_card: &'static str, other: &'static str, next: NextPass, expected: &str) {
    let rig = Rig::new();
    let at = rig.now;
    let mut api = rig.basic(vec![]);
    if matches!(
        next,
        NextPass::MissingAfterRelease | NextPass::RestartedAfterRelease
    ) {
        prior_start(&mut api.events, "build", at - 10, first_card, 1);
        api.events.push(release_event(4, at - 5, first_card, 1));
    }
    let passes = Cell::new(0);
    let first = RefCell::new(None);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            passes.set(passes.get() + 1);
            let lanes = match passes.get() {
                1 => vec![lane("build", &[first_card], 2, 0)],
                2 if matches!(next, NextPass::RestartedAfterRelease) => {
                    vec![lane("build", &[first_card, other], 2, 1)]
                }
                2 => vec![lane("build", &[other, first_card], 2, 1)],
                _ => vec![],
            };
            return (200, json!({"lanes": lanes}).to_string());
        }
        if req.path.ends_with("/starts") && first.borrow().is_none() {
            first.replace(Some(req.json()["launch"].clone()));
        }
        if let Some(launch) = first.borrow().as_ref() {
            if events_read(req) {
                let mut start = start_event(2, "build", at);
                start["launch"] = launch.clone();
                let entries = match next {
                    NextPass::Reordered
                    | NextPass::Restarted
                    | NextPass::RestartedWithoutTarget => vec![start],
                    NextPass::MissingStart
                    | NextPass::MissingAfterRelease
                    | NextPass::RestartedAfterRelease => api.events.clone(),
                    NextPass::Expired => {
                        // The pending slot now belongs to a different start.
                        start["at"] = json!(at - 600);
                        vec![start, start_event(3, "build", at)]
                    }
                };
                return (
                    200,
                    json!({"lineage": "l-1", "page": "all", "entries": entries}).to_string(),
                );
            }
            if req.path.ends_with("/claims") && req.json()["launch"] == *launch {
                return (503, problem("store", "claim temporarily unavailable"));
            }
        }
        api.answer(req)
    });
    // The second pass can outlast the first worker's 503 retries. Keep its claim
    // pending through selection, then let it finish so the next worker can claim.
    let pending = api.hold(1, |req| req.path.ends_with("/claims"));
    let restart = matches!(
        next,
        NextPass::Restarted | NextPass::RestartedWithoutTarget | NextPass::RestartedAfterRelease
    );
    let runner = if restart {
        let runner = rig.run(&api, "60");
        calls(&api, "/health", 1);
        runner.stop();
        if matches!(next, NextPass::RestartedWithoutTarget) {
            // Launches made by older versions have only the log and setup outcome.
            let start = requests(&api, "/starts")[0].json();
            let launch = start["launch"].as_str().unwrap();
            fs::remove_file(rig.path(&format!("logs/build/{launch}.setup.card"))).unwrap();
        }
        rig.run(&api, "60")
    } else {
        rig.run(&api, "1")
    };
    let claim = calls(&api, "/claims", 1)[0].json();
    let starts = calls(&api, "/starts", 2);
    assert_eq!(claim["launch"], starts[0].json()["launch"]);
    assert_eq!(claim["card"], first_card);
    pending.send(()).unwrap();
    let reported = calls(&api, "/asks", 1);
    assert_eq!(api.admissions().len(), 2);
    runner.stop();
    if restart {
        assert_eq!(requests(&api, EVENTS)[2].path, EVENTS);
    }
    assert_eq!(requests(&api, "/starts").len(), 2);
    assert!(
        reported[0].path.contains(&format!("/claim-{expected}/")),
        "{}",
        reported[0].path
    );
}

#[test]
fn a_report_that_moves_the_ceiling_time_earlier_is_said() {
    let rig = Rig::new();
    rig.settings(&(default_harnesses() + &rig.lane_settings("build", "ceiling = 1")));
    let mut api = rig.basic(vec![lane("build", &["next"], 2, 0)]);
    let waste = rig.now - 50 * 60;
    let pending = rig.now - 60;
    wasted_start(&mut api.events, "build", waste, 1);
    let start = start_event(5, "build", pending);
    api.events.push(start.clone());
    let passes = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if events_read(req) {
            passes.set(passes.get() + 1);
            if passes.get() > 1 {
                let mut log = api.events.clone();
                log.push(claim_event(
                    6,
                    "build",
                    pending + 1,
                    &start["launch"],
                    "worker",
                    1,
                ));
                let submit = json!({"verb": "submit", "card": "worker", "generation": 1,
                    "revision": {"kind": "commit", "commit": api.base}, "adopts": []});
                log.push(json!({"seq": 7, "at": pending + 2, "actor": "worker",
                    "verb": "submit", "event": submit, "opened": []}));
                return (
                    200,
                    json!({"lineage": "l-1", "page": "all", "entries": log}).to_string(),
                );
            }
        }
        if req.path == DEMAND && passes.get() == 0 {
            return (
                200,
                json!({"lanes": [lane("build", &["worker", "next"], 2, 1)]}).to_string(),
            );
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 3);
    let stderr = text(&runner.stop()).1;
    let holds: Vec<_> = run_lines(&stderr)
        .filter(|line| line.contains("build held"))
        .collect();
    assert_eq!(holds.len(), 2, "{stderr}");
    let waste = gauges::stamp(waste + 3600);
    let pending = gauges::stamp(pending + 3600);
    assert!(
        holds[0].contains(&format!("frees by {pending}")),
        "{stderr}"
    );
    assert!(holds[1].contains(&format!("frees by {waste}")), "{stderr}");
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn shared_configuration_errors_hold_each_lane_once() {
    let rig = Rig::new();
    rig.settings("[harnesses");
    let api = rig
        .basic(vec![
            lane("build", &["first"], 1, 0),
            lane("review", &["second"], 1, 0),
        ])
        .serve();
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 1);
    rig.settings("[lanes.build]\nunknown = true");
    calls(&api, "/health", 3);
    let stderr = text(&runner.stop()).1;
    for lane in ["build", "review"] {
        assert_eq!(
            stderr
                .matches(&format!("{lane} held (fault: settings:"))
                .count(),
            1,
            "{stderr}"
        );
    }
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn quiet_epoch_stalls_only_cards_left_after_pending_and_confirmed_starts() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["pending", "started", "left"], 2, 0)]);
    api.events[0]["at"] = json!(rig.now - 2 * 86400);
    api.events.push(start_event(2, "build", rig.now - 30));
    let api = api.serve();
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/claims")[0].json()["card"], "started");
    let stalls = requests(&api, "/stalls");
    assert_eq!(stalls.len(), 1, "{stderr}");
    assert_eq!(stalls[0].json()["card"], "left");
    logging::has(
        &stderr,
        &[
            " INFO ",
            "stall filed",
            r#"lane="build""#,
            r#"card="left""#,
            r#"bug="bug-1""#,
        ],
    );
    assert!(!stderr.contains("held"), "{stderr}");
}

fn expired_view(launch: &Value, lease_until: u64) -> Value {
    json!({
        "detail": {
            "counters": {"asks": 0, "attempts": 3, "replaced": 0, "rounds": 0},
            "edits": 0, "generation": 3, "notes": [], "submissions": 0,
            "role": {"kind": "work", "file": {"reference": "cmrn:demo:card/older@0", "hash": "00"},
                "pin": 1, "moves": 0, "commits": [], "relies_on": []},
            "seat": {"band": "gate", "position": 1},
            "standing": {"kind": "working", "claim": "claim-1", "generation": 3, "cut": false, "launch": launch,
                "lease_until": lease_until}
        },
        "line": {"card": "older", "lane": "expired", "stale": [], "state": "working", "waits_on": []},
        "history": [], "lineage": "l-1"
    })
}

#[test]
fn a_counter_reset_leaves_the_claim_chargeable_in_both_histories() {
    let rig = Rig::new();
    rig.settings(&(default_harnesses() + &rig.lane_settings("expired", "ceiling = 1")));
    rig.lane_table(&[("expired", "codex-exec", "model-a", "high")], &[]);
    let mut api = rig.basic(vec![lane("expired", &["next"], 1, 0)]);
    prior_start(&mut api.events, "expired", rig.now - 90, "older", 3);
    let mut view = expired_view(&api.events[1]["launch"], rig.now);
    api.events.push(json!({"seq":4, "at":rig.now - 60, "actor":"owner", "verb":"force",
        "event":{"verb":"force","card":"older","form":{"kind":"reset","counter":"attempts"},"reason":"retry"},
        "receipt":{"kind":"forced","card":"older","generation":3,"state":view["detail"]["standing"],
            "counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0}}}));
    view["history"] = json!(api.events[2..]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/older") {
            return (200, view.to_string());
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert_eq!(requests(&api, "/cards/older").len(), 1, "{stderr}");
    assert!(requests(&api, "/starts").is_empty(), "{stderr}");
    assert!(
        stderr.contains("expired held (hourly ceiling 1"),
        "{stderr}"
    );
}

#[test]
fn the_same_ceiling_time_is_said_once_across_lease_errors_and_release() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["next"], 1, 0)]);
    let at = rig.now - 180;
    for generation in 1..=5 {
        wasted_start(&mut api.events, "build", at + generation, generation);
    }
    prior_start(&mut api.events, "build", at + 60, "older", 3);
    let mut view = expired_view(&api.events[api.events.len() - 2]["launch"], rig.now);
    view["line"]["lane"] = json!("build");
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if events_read(req) {
            pass.set(pass.get() + 1);
            if pass.get() >= 5 {
                let mut log = api.events.clone();
                log.push(release_event(log.len() as u64 + 1, at + 90, "older", 3));
                return (
                    200,
                    json!({"lineage":"l-1","page":"all","entries":log}).to_string(),
                );
            }
        }
        if req.path.ends_with("/cards/older") {
            if matches!(pass.get(), 2 | 4) {
                return (503, problem("store", "lease unavailable"));
            }
            return (200, view.to_string());
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 5);
    let stderr = text(&runner.stop()).1;
    assert_eq!(stderr.matches("lease unavailable").count(), 2, "{stderr}");
    assert_eq!(
        stderr.matches("build held (hourly ceiling 6").count(),
        1,
        "{stderr}"
    );
    assert!(stderr.contains(&gauges::stamp(at + 1 + 3600)), "{stderr}");
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn cancellation_stops_only_the_affected_workers() {
    cancel_workers(false);
}

#[test]
fn cancellation_reaches_detached_workers_after_restart() {
    cancel_workers(true);
}

fn cancel_workers(restart: bool) {
    let rig = Rig::new();
    let lanes = ["build", "review", "other"];
    rig.configure(&lanes.map(|name| (name, "codex-exec", "model-a", "high")));
    tool(
        &rig.path("bin"),
        "harness",
        r#"
finish() {
    sleep 1
    echo saved > source
    printf '{"summary":"Finished during grace"}' > .cm/result.json
    exit 0
}
trap finish TERM
touch ready
i=0
while [ ! -f "$HOME/finish" ] && [ "$i" -lt 600 ]; do
    sleep .05
    i=$((i + 1))
done
printf '{"ask":"normal exit"}' > .cm/result.json
"#,
    );
    let service = rig.basic(lanes.map(|name| lane(name, &[name], 1, 0)).into());
    let cancelled = rig.path("cancelled.json");
    let api = StandIn::start(move |req, _| {
        if cancelled.exists() {
            match req.path.split('?').next().unwrap() {
                DEMAND => return (200, json!({"lanes": []}).to_string()),
                EVENTS => return (200, fs::read_to_string(&cancelled).unwrap()),
                _ => {}
            }
        }
        service.answer(req)
    });
    use common::telemetry::{attribute, collector, spans};
    let otlp = collector();
    let mut command = rig.cmd(&api);
    command
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json");
    let runner = rig.run_with(command, if restart { "60" } else { "1" });
    let mut events = Vec::new();
    let mut workers = BTreeMap::new();
    for claim in calls(&api, "/claims", 3) {
        let body = claim.json();
        let card = body["card"].as_str().unwrap();
        let launch = &body["launch"];
        let seq = events.len() as u64 + 1;
        let mut start = start_event(seq, card, rig.now);
        start["launch"] = launch.clone();
        events.extend([start, claim_event(seq + 1, card, rig.now, launch, card, 1)]);
        let launch = launch.as_str().unwrap();
        let tree = rig.path(&format!("trees.noindex/{card}/{launch}"));
        let log = rig.path(&format!("logs/{card}/{launch}.log"));
        until(|| tree.join("ready").exists().then_some(()));
        workers.insert(card.to_owned(), (tree, log));
    }
    calls(&api, "/health", 1);
    events.push(
        json!({"seq": 7, "at": rig.now, "actor": "test", "verb": "cancel",
        "event": {"verb": "cancel", "card": "build", "dependents": "cancel", "reason": "obsolete"},
        "receipt": {"kind": "cancelled", "cards": ["build", "REVIEW"]}}),
    );
    fs::write(
        rig.path("pending.json"),
        json!({"lineage": "l-1", "page": "all", "entries": events}).to_string(),
    )
    .unwrap();
    let publish = || fs::rename(rig.path("pending.json"), rig.path("cancelled.json")).unwrap();
    let began = Instant::now();
    let runner = if restart {
        runner.stop();
        publish();
        rig.run(&api, "60")
    } else {
        publish();
        runner
    };
    let finished = |name: &str| {
        let log = fs::File::open(&workers[name].1).unwrap();
        until(|| match log.try_lock() {
            Ok(()) => Some(()),
            Err(fs::TryLockError::WouldBlock) => None,
            Err(fs::TryLockError::Error(error)) => panic!("{error}"),
        });
    };
    finished("build");
    finished("review");
    let elapsed = began.elapsed();
    let other_running = !workers["other"].0.join(".cm/result.json").exists();
    fs::write(rig.path("home/finish"), "").unwrap();
    finished("other");
    runner.stop();
    assert!(
        elapsed >= Duration::from_secs(5),
        "short grace: {elapsed:?}"
    );
    assert!(other_running);
    let reports: Vec<_> = api
        .requests()
        .into_iter()
        .filter(|req| req.path.contains("/claims/"))
        .collect();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].path.ends_with("/claim-other/asks"));
    let all = spans(&otlp, "/v1/traces", "Finished during grace");
    for name in ["build", "review"] {
        let worker = all
            .iter()
            .find(|span| {
                span["name"] == "cm.worker" && attribute(span, "cm.card")["stringValue"] == name
            })
            .unwrap();
        assert_eq!(attribute(worker, "cm.outcome")["stringValue"], "cancelled");
        let tree = &workers[name].0;
        assert_eq!(fs::read_to_string(tree.join("source")).unwrap(), "saved\n");
        assert!(tree.join(".cm/result.json").exists());
        assert_eq!(
            sh(tree, &["rev-parse", "HEAD"]),
            sh(tree, &["rev-parse", "main"])
        );
    }
}

#[test]
fn expired_and_cut_claims_cost_a_slot_while_a_cancelled_card_does_not() {
    let rig = Rig::new();
    rig.configure(&[
        ("expired", "codex-exec", "model-a", "high"),
        ("cut-short", "codex-exec", "model-a", "high"),
        ("cancelled", "codex-exec", "model-a", "high"),
    ]);
    let settings = ["expired", "cut-short", "cancelled"]
        .iter()
        .map(|lane| rig.lane_settings(lane, "ceiling = 1"))
        .collect::<String>();
    rig.settings(&(default_harnesses() + &settings));
    let mut api = rig.basic(vec![
        lane("expired", &["next-expired"], 1, 0),
        lane("cut-short", &["next-cut"], 1, 0),
        lane("cancelled", &["next-cancelled"], 1, 0),
    ]);
    let at = rig.now - 90;
    prior_start(&mut api.events, "expired", at, "older", 3);
    let launch = api.events[1]["launch"].clone();
    prior_start(&mut api.events, "cut-short", at, "cut-card", 1);
    api.events.push(
        json!({"seq": 6, "at": at + 2, "actor": "test", "verb": "lapse",
        "event": {"verb": "lapse", "card": "cut-card", "generation": 1}, "opened": []}),
    );
    prior_start(&mut api.events, "cancelled", at, "cancelled-card", 1);
    api.events.push(json!({"seq": 9, "at": at + 2, "actor": "test", "verb": "cancel",
        "event": {"verb": "cancel", "card": "cancelled-card", "dependents": "keep", "reason": "obsolete"}, "opened": []}));
    let lease_until = rig.now;
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/cards/older") {
            let view = expired_view(&launch, lease_until);
            return (200, view.to_string());
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    calls(&api, "/asks", 1);
    let stderr = text(&runner.stop()).1;
    for name in ["expired", "cut-short"] {
        assert!(
            stderr.contains(&format!(
                "{name} held (hourly ceiling 1 for wasted starts, frees by"
            )),
            "{stderr}"
        );
    }
    assert_eq!(requests(&api, "/cards/older").len(), 1);
    let starts = requests(&api, "/starts");
    assert_eq!(starts.len(), 1);
    assert!(starts[0].path.ends_with("/cancelled/starts"));
}

#[test]
fn an_unanswered_start_reserves_budget_but_only_confirmation_prevents_a_stall() {
    let rig = Rig::new();
    rig.settings(&(default_harnesses() + &rig.lane_settings("build", "ceiling = 1")));
    let mut api = rig.basic(vec![lane("build", &["first", "next"], 2, 0)]);
    api.events[0]["at"] = json!(rig.now - 2 * 86400);
    let first = RefCell::new(None);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            let launch = req.json()["launch"].clone();
            if first.borrow().is_none() {
                first.replace(Some(launch));
                return (503, problem("store", "start reply lost"));
            }
            if first.borrow().as_ref() == Some(&launch) {
                return (409, problem("nothing_claimable", "retry refused"));
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    let attempts = requests(&api, "/starts");
    assert_eq!(attempts.len(), 2, "{stderr}");
    assert_eq!(attempts[0].json(), attempts[1].json());
    assert!(stderr.contains("retry refused"), "{stderr}");
    assert!(rig.status()["blocked_starts"].is_null());
    assert!(
        stderr.contains("build held (hourly ceiling 1 for wasted starts, frees by"),
        "{stderr}"
    );
    assert!(requests(&api, "/claims").is_empty());
    let stalled: Vec<_> = requests(&api, "/stalls")
        .iter()
        .map(|req| req.json()["card"].clone())
        .collect();
    assert_eq!(stalled, ["first"]);
}

#[test]
fn a_confirmed_start_whose_worker_never_launches_preserves_the_previous_hold() {
    let rig = Rig::new();
    let mut api = rig.basic(vec![lane("build", &["card"], 1, 0)]);
    api.events[0]["at"] = json!(rig.now - 2 * 86400);
    api.events.push(
        json!({"seq":2,"at":rig.now - 2 * 86400,"actor":"run","verb":"file",
        "event":{"verb":"file","filing":{"kind":"fault","lane":"build"},"reason":"an old fault"}}),
    );
    let logs = rig.path("logs/build");
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            pass.set(pass.get() + 1);
            if pass.get() == 3 {
                return (
                    200,
                    json!({"lanes":[lane("build", &["card"], 0, 0)]}).to_string(),
                );
            }
            return (200, api.demand.to_string());
        }
        if req.path == BOARD && pass.get() != 2 {
            return (
                200,
                board(json!([{"lane":"build","paused":true}])).to_string(),
            );
        }
        if req.path.ends_with("/starts") {
            // A folder where the worker's log goes stops its launch.
            let launch = req.json()["launch"].as_str().unwrap().to_owned();
            fs::create_dir_all(logs.join(launch + ".log")).unwrap();
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 3);
    let stderr = text(&runner.stop()).1;
    assert_eq!(
        stderr.matches("build held (fault: an old fault)").count(),
        1,
        "{stderr}"
    );
    assert_eq!(requests(&api, "/starts").len(), 1);
    assert!(stderr.contains("cm run: starts: build launch="), "{stderr}");
    assert!(requests(&api, "/claims").is_empty());
    // The paused passes still file stalls. Only the confirmed start skips one.
    assert_eq!(requests(&api, "/stalls").len(), 2, "{stderr}");
}

#[test]
fn a_board_outage_still_files_stalls_after_pending_starts() {
    let rig = Rig::new();
    let mut preflight = lane("preflight", &["item~pre~1"], 1, 0);
    preflight["outside"] = json!({
        "item~pre~1": [{"after": gauges::stamp(rig.now - 60), "met": true}]
    });
    let mut api = rig.basic(vec![preflight, lane("build", &["pending", "left"], 2, 0)]);
    api.events[0]["at"] = json!(rig.now - 2 * 86400);
    api.events.push(start_event(2, "build", rig.now - 30));
    let api = StandIn::start(move |req, _| {
        if req.path == BOARD {
            return (503, problem("store", "board unavailable"));
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/health", 1);
    let stderr = text(&runner.stop()).1;
    assert!(stderr.contains("board unavailable"), "{stderr}");
    assert!(requests(&api, "/starts").is_empty());
    let stalls = requests(&api, "/stalls");
    assert_eq!(stalls.len(), 1, "{stderr}");
    assert_eq!(stalls[0].json()["card"], "left");
}

#[test]
fn a_new_release_time_or_lane_fault_changes_the_hold_and_a_read_recovers() {
    let rig = Rig::new();
    rig.settings(&(default_harnesses() + &rig.lane_settings("build", "ceiling = 1")));
    let mut api = rig.basic(vec![lane("build", &["work"], 1, 0)]);
    let at = rig.now - 180;
    wasted_start(&mut api.events, "build", at, 1);
    let pass = Cell::new(0);
    let api = StandIn::start(move |req, _| {
        if req.path == DEMAND {
            pass.set(pass.get() + 1);
        }
        if events_read(req) && pass.get() >= 3 {
            let mut entries = api.events.clone();
            wasted_start(&mut entries, "build", at + 60, 2);
            return (
                200,
                json!({"lineage":"l-1","page":"all","entries":entries}).to_string(),
            );
        }
        if req.path == BOARD {
            match pass.get() {
                2 | 4 => return (503, problem("store", "board unavailable")),
                5 => {
                    return (
                        200,
                        board(json!([{"lane":"build","paused":true}])).to_string(),
                    );
                }
                _ => {}
            }
        }
        api.answer(req)
    });
    let runner = rig.run(&api, "1");
    calls(&api, "/health", 7);
    let stderr = text(&runner.stop()).1;
    let holds: Vec<_> = run_lines(&stderr)
        .filter(|line| line.contains("build held"))
        .collect();
    assert_eq!(holds.len(), 4, "{stderr}");
    assert!(holds[0].contains(&gauges::stamp(at + 3600)), "{stderr}");
    assert!(holds[1].contains(&gauges::stamp(at + 3660)), "{stderr}");
    assert!(holds[2].contains("fault: lane is paused"), "{stderr}");
    assert_eq!(holds[3], holds[1]);
    assert_eq!(
        stderr.matches("board unavailable. Skipping starts").count(),
        2,
        "{stderr}"
    );
    assert!(requests(&api, "/starts").is_empty());
}

#[test]
fn spend_keeps_the_loops_kit_and_price_after_settings_change() {
    let rig = Rig::new();
    let path = rig.path("settings.toml");
    tool(
        &rig.path("bin"),
        "harness",
        r#"
cat >/dev/null
echo '{"usage":{"input_tokens":1000000,"cached_input_tokens":1000000,"output_tokens":500000}}'
echo '{"ask":"test worker finished"}' > .cm/result.json"#,
    );
    let state = rig.basic(vec![lane("build", &["one"], 1, 0)]);
    let api = StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            fs::write(&path, "").unwrap();
        }
        state.answer(req)
    });
    let runner = rig.run(&api, "60");
    calls(&api, "/asks", 1);
    runner.stop();
    let record: Value =
        serde_json::from_slice(&fs::read(rig.path("state/cm/spend.jsonl")).unwrap()).unwrap();
    assert_eq!(
        record["launch"],
        requests(&api, "/starts")[0].json()["launch"]
    );
    assert_eq!(record["card"], "one");
    assert_eq!(record["model"], "model-a");
    assert_eq!(record["harness"], "codex-exec");
    assert_eq!(record["effort"], "high");
    assert_eq!(record["cost_usd"], 4.5);
}

#[test]
fn a_changed_loop_list_warns_before_expiry_and_still_runs() {
    let rig = Rig::new();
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
            "--template",
            "loop",
            "--template",
            "board:read:all",
            "--for",
            "12h",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let file = rig.path("tokens/demo/@run.jwt");
    let old = fs::read(&file).unwrap();
    let api = rig.basic(vec![]).serve();
    let runner = rig.run(&api, "60");
    calls(&api, LOOP, 1);
    let log = text(&runner.stop()).1;
    let status = rig.status();
    for hint in ["slot run", "extra", "board:read:all", "cm token mint"] {
        assert!(
            status["remint"][0].as_str().unwrap().contains(hint),
            "{status}"
        );
        assert!(log.contains(hint), "{log}");
    }
    assert!(old == fs::read(file).unwrap());
}
