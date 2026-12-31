//! Operator shortcuts through the same API and worktree setup as a launched worker.

use super::*;

#[path = "dry.rs"]
mod dry;

const ASK: &str = r#"#!/bin/sh
case "$*" in "auth status"|"login status") exit 2 ;; esac
set -eu
cat > .cm/packet-seen
printf '{"ask":"Human decision needed"}\n' > .cm/result.json
"#;

/// Where a manual start on `lane-a` makes its clone: beside the settings file.
const TREES: &str = "config/cm/trees.noindex/lane-a";

pub(super) struct Operator {
    dir: tempfile::TempDir,
    work: PathBuf,
    tokens: PathBuf,
    base: String,
}

impl Operator {
    pub(super) fn new(adopts: bool, files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", files);
        token(&tokens, "demo", "read", None);
        let fixture = Self {
            dir,
            work,
            tokens,
            base,
        };
        let config = fixture.path("config/cm");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("config.toml"), "epoch = 'demo'\n").unwrap();
        std::fs::write(
            config.join("lanes.toml"),
            format!(
                r#"[files]
"template/worker" = "recipes/worker.md"
[[lanes]]
worker = "model"
kit = {{ harness = "codex-exec", model = "test-model", effort = "low", recipe = {{ template = "worker", rules = [], skills = [] }} }}
limits = {{ capacity = 1, lease = 3600, attempts = 3 }}
lane = {{ name = "lane-a", asks = 2, preflight = false, after = [], adopts = {adopts} }}
"#
            ),
        )
        .unwrap();
        fixture.settings(r#"["harness"]"#);
        fixture.github("o/r");
        tool(&fixture.path("bin"), "harness", ASK);
        tool(&fixture.path("bin"), "codex", "exit 2");
        tool(&fixture.path("bin"), "claude", "exit 2");
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cm"), fixture.path("bin/cm")).unwrap();
        fixture.gauge(
            "codex",
            None,
            r#"printf '[{"usage":{"secondary":{"usedPercent":0}}}]\n'"#,
        );
        fixture
    }

    pub(super) fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// Puts the fixture's origin on its GitHub as `name`.
    fn github(&self, name: &str) {
        common::github(
            self.dir.path(),
            &self.path("github"),
            name,
            &self.path("origin.git"),
        );
    }

    /// The harness's command. The lane has a table and nothing in it.
    fn settings(&self, command: &str) {
        std::fs::write(
            self.path("config/cm/settings.toml"),
            format!(
                "[harnesses]\ncodex-exec = {command}\n\
                 [lanes.lane-a]\n",
            ),
        )
        .unwrap();
    }

    fn settings_prefix(&self, prefix: &str) {
        let path = self.path("config/cm/settings.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{prefix}\n{text}")).unwrap();
    }

    fn kitless(&self, lane: &str, adopts: bool) {
        let limits = if lane == "script" {
            "limits = { capacity = 1, lease = 3600, attempts = 3 }\n"
        } else {
            ""
        };
        std::fs::write(
            self.path("config/cm/lanes.toml"),
            format!(
                "[files]\n[[lanes]]\nworker = {lane:?}\nkit = false\n{limits}\
                 lane = {{ name = 'lane-a', asks = 2, preflight = false, after = [], adopts = {adopts} }}\n"
            ),
        ).unwrap();
    }

    /// Moves the lane table into a checkout of the card files, which holds card-1's file for
    /// `repo`, and gives that card's view.
    fn card_files(&self, repo: &str) -> String {
        let text = format!("+++\nrepo = '{repo}'\n+++\n");
        let checkout = repository(&self.path("cards"), &[("demo/card-1.md", &text)]);
        let lanes = checkout.join("lanes.toml");
        std::fs::rename(self.path("config/cm/lanes.toml"), &lanes).unwrap();
        std::fs::write(
            self.path("config/cm/config.toml"),
            format!("epoch = 'demo'\nlanes = {lanes:?}\n"),
        )
        .unwrap();
        token(&self.tokens, "demo", "read", None);
        let pin = sh(&checkout, &["rev-parse", "HEAD"]);
        json!({
            "detail":{"counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
                "edits":0,"generation":1,"notes":[],"submissions":0,
                "role":{"kind":"work","pin":1,"moves":0,"commits":[pin],"relies_on":[],
                    "file":{"reference":format!("cmrn:demo:card/card-1@{pin}"),
                        "hash":sha256(&text)}},
                "seat":{"band":"work","position":1},"standing":{"kind":"planned"}},
            "line":{"card":"card-1","lane":"lane-a","stale":[],"state":"planned","waits_on":[]},
            "history":[],"lineage":"l-1"
        })
        .to_string()
    }

    pub(super) fn claude(&self) -> PathBuf {
        let profile = self.path(".claude-testing");
        std::fs::create_dir(&profile).unwrap();
        for file in ["lanes.toml", "settings.toml"] {
            let path = self.path(&format!("config/cm/{file}"));
            let text = std::fs::read_to_string(&path)
                .unwrap()
                .replace("codex-exec", "claude-print")
                .replace("\"test-model\"", "\"claude-test-model\"");
            std::fs::write(path, text).unwrap();
        }
        profile
    }

    pub(super) fn gauge(&self, account: &str, profile: Option<&Path>, read: &str) {
        let args = match profile {
            None => format!("usage --provider {account} --json"),
            Some(_) => "usage --provider claude --source cli --json".to_owned(),
        };
        let profile = profile.map_or("", |path| path.to_str().unwrap());
        tool(
            &self.path("bin"),
            "codexbar",
            &format!(
                r#"set -eu
printf '%s\n' "$*" >> "$HOME/gauge-calls"
test "$*" = '{args}'
test "${{CLAUDE_CONFIG_DIR:-}}" = '{profile}'
{read}"#
            ),
        );
    }

    fn cmd(&self, api: &StandIn) -> Command {
        self.command(api, env!("CARGO_BIN_EXE_cm"))
    }

    fn retry(&self, api: &StandIn, line: &str) -> Output {
        self.command(api, "sh")
            .args(["-c", line])
            .env("CM_PATIENCE_SECONDS", "5")
            .output()
            .unwrap()
    }

    fn command(&self, api: &StandIn, program: &str) -> Command {
        api.quota();
        let mut cmd = Command::new(program);
        common::telemetry::isolate(&mut cmd);
        cmd.current_dir(self.dir.path())
            .env("HOME", self.dir.path())
            .env_remove("CODEX_HOME")
            .env_remove("CODEX_SQLITE_HOME")
            .env("XDG_STATE_HOME", self.tokens.join("state"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", &self.tokens)
            .env_remove("CM_EPOCH")
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", "commit.gpgsign")
            .env("GIT_CONFIG_VALUE_0", "false");
        cmd
    }

    pub(super) fn work(&self, api: &StandIn) -> Command {
        let mut cmd = self.cmd(api);
        cmd.args(["work", "--lane", "lane-a"]);
        cmd
    }

    pub(super) fn claim(&self) -> Value {
        reply("work", "claim-operator", &self.base, FAR)
    }

    fn clone_of(&self, start: &Request) -> PathBuf {
        self.path(TREES)
            .join(start.json()["launch"].as_str().unwrap())
    }
}

fn retry_line(out: &Output) -> String {
    text(out)
        .1
        .lines()
        .find(|line| line.starts_with("cm --epoch"))
        .unwrap()
        .to_owned()
}

fn started(req: &Request) -> (u16, String) {
    (
        200,
        json!({"lane": "lane-a", "launch": req.json()["launch"]}).to_string(),
    )
}

pub(super) fn work_api(claim: Value) -> StandIn {
    api(claim, |req, _| {
        req.path.ends_with("/starts").then(|| started(req))
    })
}

fn demand(cards: &[&str]) -> String {
    json!({"lanes": [{"lane": "lane-a", "claimable": cards, "starts_pending": 0,
        "starts_unclaimed": 0, "capacity_left": 1}]})
    .to_string()
}

pub(super) fn weekly(used: u64, reset: Option<&str>) -> String {
    let reading = json!([{"usage": {"secondary": {"usedPercent": used, "resetsAt": reset}}}]);
    format!("printf '%s\\n' '{reading}'")
}

#[test]
fn a_manual_start_gets_the_permissions_from_above_its_lane_table() {
    let op = Operator::new(false, FILES);
    let command = r#"["codex", "exec", "{permissions}", "-"]"#;
    op.settings(command);
    let record = format!(
        "printf '%s\\n' \"$@\" > \"$HOME/args\"\ncp .codex/rules/cm.rules \"$HOME/rules\"\n\
         git status --porcelain > \"$HOME/status\"\n{ASK}"
    );
    tool(&op.path("bin"), "codex", &record);
    let api = work_api(op.claim());
    let out = op.work(&api).output().unwrap();
    let error = text(&out).1;
    assert!(!out.status.success());
    assert!(
        error.contains("harness codex-exec asks for {permissions}: "),
        "{error}"
    );
    assert!(error.contains("permissions.toml"), "{error}");
    assert!(api.requests().is_empty());

    std::fs::write(
        op.path("config/permissions.toml"),
        "look_at = [['git', 'push']]\n",
    )
    .unwrap();
    let out = op.work(&api).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let read = |name: &str| std::fs::read_to_string(op.path(name)).unwrap();
    let args = read("args");
    assert!(
        args.contains("\n--ignore-user-config\n--strict-config\n"),
        "{args}"
    );
    let clone = std::fs::read_dir(op.path(TREES)).unwrap().next().unwrap();
    let clone = clone.unwrap().path().canonicalize().unwrap();
    let trusted = format!("projects={{{clone:?}={{trust_level=\"trusted\"}}}}");
    assert!(args.lines().any(|arg| arg == trusted), "{trusted}: {args}");
    assert!(read("rules").contains("[\"git\",\"push\"]"));
    assert_eq!(read("status"), "");
}

#[test]
fn manual_model_starts_hold_at_the_weekly_ceiling_or_with_an_unreadable_gauge() {
    for (account, ceiling) in [("codex", 95), ("claude:testing", 90)] {
        let op = Operator::new(false, FILES);
        let profile = (account != "codex").then(|| op.claude());
        let api = work_api(op.claim());
        for (script, why) in [
            (weekly(ceiling, None), format!("{ceiling}% weekly")),
            ("exit 17".to_owned(), "weekly gauge unread".to_owned()),
        ] {
            op.gauge(account, profile.as_deref(), &script);
            for recorded in [false, true] {
                let mut cm = op.work(&api);
                cm.arg("--worktree").arg(&op.work);
                if recorded {
                    cm.args(["--launch", "recorded"]);
                }
                let out = cm.output().unwrap();
                let err = text(&out).1;
                assert!(!out.status.success(), "{err}");
                assert!(err.contains(account), "{err}");
                assert!(err.contains(&why), "{err}");
                assert!(!err.contains("owner note:"), "{err}");
                assert!(api.other_requests().is_empty());
                assert!(!op.work.join(".cm").exists());
            }
        }
        let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
        assert_eq!(calls.lines().count(), 6, "{calls}");
    }
}

#[test]
fn direct_commands_check_the_program_before_claiming_with_or_without_lanes() {
    for (program, account, ceiling) in [("codex", "codex", 95), ("claude", "claude:testing", 90)] {
        for lanes in [true, false] {
            let op = Operator::new(false, FILES);
            if !lanes {
                std::fs::remove_file(op.path("config/cm/lanes.toml")).unwrap();
            }
            let profile = op.path(".claude-testing");
            std::fs::create_dir(&profile).unwrap();
            let expected = (program == "claude").then_some(profile.as_path());
            let script = format!(
                r#"case "$*" in "auth status"|"login status") exit 2 ;; esac
printf '%s' "$CLAUDE_CONFIG_DIR" > "$HOME/ran"
{ASK}"#
            );
            tool(&op.path("bin"), program, &script);
            let api = work_api(op.claim());
            let mut cmd = op.work(&api);
            cmd.env("CLAUDE_CONFIG_DIR", &profile)
                .args(["--launch", "recorded", "--worktree"])
                .arg(&op.work)
                .args(["--", program, "-"]);
            for (script, why) in [
                (weekly(ceiling, None), format!("{ceiling}% weekly")),
                ("exit 17".to_owned(), "weekly gauge unread".to_owned()),
            ] {
                op.gauge(account, expected, &script);
                let out = cmd.output().unwrap();
                let err = text(&out).1;
                assert!(!out.status.success(), "{account}, lanes={lanes}: {err}");
                assert!(err.contains(account) && err.contains(&why), "{err}");
                assert!(api.other_requests().is_empty());
                assert!(!op.path("ran").exists());
            }
            op.gauge(account, expected, &weekly(ceiling - 1, None));
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{:?}", text(&out));
            assert!(api.other_requests()[0].path.ends_with("/claims"));
            assert_eq!(
                std::fs::read_to_string(op.path("ran")).unwrap(),
                profile.to_str().unwrap()
            );
            let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
            assert_eq!(calls.lines().count(), 4, "{calls}");
        }
    }
}

#[test]
fn direct_commands_check_case_variants_by_name_and_path() {
    for (program, variant) in [("codex", "Codex"), ("claude", "Claude")] {
        let op = Operator::new(false, FILES);
        tool(&op.path("bin"), program, ASK);
        let original = op.path(&format!("bin/{program}"));
        for name in [variant.to_owned(), program.to_ascii_uppercase()] {
            // Give case-sensitive test filesystems the same alias as a Mac volume.
            let alias = op.path(&format!("bin/{name}"));
            if !alias.exists() {
                std::fs::hard_link(&original, alias).unwrap();
            }
        }
        let api = work_api(op.claim());
        for arg in [
            PathBuf::from(variant),
            op.path(&format!("bin/{}", program.to_ascii_uppercase())),
        ] {
            let mut cmd = op.work(&api);
            cmd.args(["--launch", "recorded", "--worktree"])
                .arg(&op.work)
                .arg("--")
                .arg(arg);
            check_direct_hold(&op, &api, &mut cmd, program);
        }
    }
}

#[test]
fn direct_commands_still_check_with_an_inherited_loop_launch() {
    for program in ["codex", "claude"] {
        let op = Operator::new(false, FILES);
        tool(&op.path("bin"), program, ASK);
        let api = work_api(op.claim());
        let mut cmd = op.work(&api);
        cmd.env("CM_RUN_WORKER_LAUNCH", "recorded")
            .args(["--launch", "recorded", "--card", "card-1", "--worktree"])
            .arg(&op.work)
            .args(["--", program]);
        check_direct_hold(&op, &api, &mut cmd, program);
    }
}

fn check_direct_hold(op: &Operator, api: &StandIn, cmd: &mut Command, program: &str) {
    let profile = op.path(".claude-testing");
    let account = if program == "claude" {
        let before = api.requests().len();
        let out = cmd.env_remove("CLAUDE_CONFIG_DIR").output().unwrap();
        assert!(
            !out.status.success() && text(&out).1.contains("CLAUDE_CONFIG_DIR"),
            "{:?}",
            text(&out)
        );
        assert_eq!(api.requests().len(), before);
        std::fs::create_dir_all(&profile).unwrap();
        cmd.env("CLAUDE_CONFIG_DIR", &profile);
        "claude:testing"
    } else {
        "codex"
    };
    op.gauge(
        account,
        (program == "claude").then_some(&profile),
        &weekly(100, None),
    );
    let out = cmd.output().unwrap();
    assert!(
        !out.status.success()
            && text(&out)
                .1
                .contains(&format!("{account} weekly gauge: 100% weekly")),
        "{:?}",
        text(&out)
    );
    assert!(api.other_requests().is_empty());
    assert!(!op.work.join(".cm/packet-seen").exists());
}

#[test]
fn direct_scripts_keep_the_lane_table_requirement_with_explicit_settings() {
    let op = Operator::new(false, FILES);
    std::fs::remove_file(op.path("config/cm/lanes.toml")).unwrap();
    let api = work_api(op.claim());
    let mut cmd = op.work(&api);
    cmd.args(["--launch", "recorded", "--worktree"])
        .arg(&op.work);
    let out = cmd
        .args(["--settings", "missing.toml", "--", "harness"])
        .output()
        .unwrap();
    assert!(
        !out.status.success() && text(&out).1.contains("lanes.toml"),
        "{:?}",
        text(&out)
    );
    assert!(api.requests().is_empty());
    let out = op
        .work(&api)
        .args(["--launch", "recorded", "--worktree"])
        .arg(&op.work)
        .args(["--", "harness"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(op.work.join(".cm/packet-seen").is_file());
    assert!(!op.path("gauge-calls").exists());
}

#[test]
fn direct_claude_requires_a_home_profile_even_on_a_configured_claude_lane() {
    let op = Operator::new(false, FILES);
    op.claude();
    std::fs::create_dir(op.path(".claude-memory")).unwrap();
    let api = work_api(op.claim());
    tool(&op.path("bin"), "claude", r#"touch "$HOME/ran""#);
    for dir in [
        None,
        Some(PathBuf::from(".claude-testing")),
        Some(op.path("other/.claude-testing")),
        Some(op.path(".claude-memory")),
        Some(op.path(".claude-missing")),
    ] {
        let mut cmd = op.work(&api);
        cmd.env_remove("CLAUDE_CONFIG_DIR");
        if let Some(path) = &dir {
            cmd.env("CLAUDE_CONFIG_DIR", path);
        }
        let out = cmd
            .args(["--launch", "recorded", "--worktree"])
            .arg(&op.work)
            .args(["--", "claude", "-p"])
            .output()
            .unwrap();
        let err = text(&out).1;
        assert!(
            !out.status.success() && err.contains("CLAUDE_CONFIG_DIR"),
            "{dir:?}: {err}"
        );
        assert!(api.requests().is_empty());
        assert!(!op.path("gauge-calls").exists());
        assert!(!op.path("ran").exists());
    }
}

#[test]
fn direct_claude_reports_profile_and_settings_errors_together() {
    let op = Operator::new(false, FILES);
    tool(&op.path("bin"), "claude", ASK);
    let api = work_api(op.claim());
    let out = op
        .work(&api)
        .env_remove("HOME")
        .env("CLAUDE_CONFIG_DIR", op.path(".claude-testing"))
        .args(["--launch", "recorded", "--worktree"])
        .arg(&op.work)
        .args(["--settings", "missing.toml", "--", "claude"])
        .output()
        .unwrap();
    let err = text(&out).1;
    assert!(!out.status.success(), "{err}");
    assert!(
        err.contains("HOME") && err.contains("missing.toml"),
        "{err}"
    );
    assert!(api.requests().is_empty());
    assert!(!op.path("gauge-calls").exists());
}

#[test]
fn a_weekly_hold_removes_only_the_clone_made_for_this_start_or_resume() {
    let op = Operator::new(false, FILES);
    op.gauge("codex", None, &weekly(99, None));
    let api = work_api(op.claim());
    let fresh = op.path("new checkout");
    let local = op.work.join("src.txt");
    std::fs::write(&local, "local edits").unwrap();
    for recorded in [false, true] {
        for dir in [&op.work, &fresh] {
            let mut cmd = op.work(&api);
            if recorded {
                cmd.args(["--launch", "recorded"]);
            }
            let out = cmd.arg("--worktree").arg(dir).output().unwrap();
            assert!(!out.status.success(), "{:?}", text(&out));
            assert!(text(&out).1.contains("weekly gauge"));
            assert!(api.other_requests().is_empty());
            assert_eq!(std::fs::read_to_string(&local).unwrap(), "local edits");
            assert!(!fresh.try_exists().unwrap());
        }
    }
}

#[test]
fn new_work_refuses_commands_and_kitless_lanes_before_demand_or_setup() {
    for lane in ["model", "person", "script"] {
        let op = Operator::new(false, FILES);
        if lane != "model" {
            op.kitless(lane, false);
        }
        token(&op.tokens, "demo", "run", None);
        for name in ["codex", "Codex", "harness"] {
            tool(&op.path("bin"), name, r#"touch "$HOME/ran""#);
        }
        let api = work_api(op.claim());
        for command in [
            &["codex", "exec", "-"][..],
            &["Codex", "exec", "-"],
            &["env", "codex", "exec", "-"],
            &["sh", "-c", "codex exec -"],
            &[],
        ] {
            if lane == "model" && command.is_empty() {
                continue;
            }
            for named in [false, true] {
                let mut cm = op.work(&api);
                if named {
                    cm.args(["--card", "card-1"]);
                }
                if !command.is_empty() {
                    cm.arg("--").args(command);
                }
                let out = cm.output().unwrap();
                let err = text(&out).1;
                assert!(!out.status.success(), "{lane} {command:?}: {err}");
                assert!(err.contains("--launch") && err.contains("command"), "{err}");
                if command.is_empty() {
                    assert!(
                        err.contains("no kit") && err.contains("-- <command>"),
                        "{err}"
                    );
                }
                assert!(api.requests().is_empty(), "{err}");
                for path in ["gauge-calls", TREES, "ran"] {
                    assert!(!op.path(path).exists(), "{path}: {err}");
                }
            }
        }
    }
}

#[test]
fn manual_push_through_authorizes_the_start_once_across_api_retries() {
    let op = Operator::new(false, FILES);
    let boundary = time::OffsetDateTime::now_utc() + time::Duration::seconds(5);
    let reset = stamp(boundary);
    op.gauge("codex", None, &weekly(99, Some(&reset)));
    let claim = op.claim();
    let api = StandIn::start(move |req, n| match n {
        0 => {
            let before_boundary = time::OffsetDateTime::now_utc() < boundary;
            std::thread::sleep((boundary - time::OffsetDateTime::now_utc()).unsigned_abs());
            if before_boundary {
                (503, problem("store", "start reply was lost"))
            } else {
                (
                    409,
                    problem("nothing_claimable", "first send passed the test boundary"),
                )
            }
        }
        1 => started(req),
        2 => (200, claim.to_string()),
        _ => (200, receipt("asked")),
    });
    api.on_quota(move |req, _| {
        (
            200,
            if req.method == "GET" {
                quota::accounts(&["codex"])
            } else {
                quota::grant("codex", boundary.unix_timestamp() as u64)
            },
        )
    });
    let out = op
        .work(&api)
        .env("CM_PATIENCE_SECONDS", "12")
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert_eq!(api.admissions().len(), 1);
    common::quota::assert_scope(&api.admissions()[0], "work");
    let seen = api.workflow();
    assert_eq!(seen.len(), 4);
    assert!(seen[0].path.ends_with("/starts"));
    assert_eq!(seen[0].json(), seen[1].json());
    assert_eq!(seen[0].json()["launch"], seen[2].json()["launch"]);
    assert!(seen[3].path.ends_with("/asks"));
    let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
    assert_eq!(calls.lines().count(), 1, "{calls}");
}

#[test]
fn admission_expires_while_retry_output_blocks() {
    use std::io::Read;
    use std::process::Stdio;

    let op = Operator::new(false, FILES);
    let boundary = time::OffsetDateTime::now_utc() + time::Duration::seconds(5);
    let api = work_api(op.claim());
    api.on_quota(move |req, _| {
        (
            200,
            if req.method == "GET" {
                quota::accounts(&["codex"])
            } else {
                quota::grant("codex", boundary.unix_timestamp() as u64)
            },
        )
    });
    let (stderr, mut reader, written) = full_stderr();
    let child = op
        .work(&api)
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .unwrap();
    let read_in_time = wait_for(3, || op.path("gauge-calls").is_file());
    let before = api.other_requests();
    let passed = wait_for(8, || time::OffsetDateTime::now_utc() >= boundary);
    std::thread::scope(|scope| {
        let drain = scope.spawn(|| {
            let mut stderr = Vec::new();
            reader.read_to_end(&mut stderr).unwrap();
            String::from_utf8(stderr.split_off(written)).unwrap()
        });
        let out = child.wait_with_output().unwrap();
        let stderr = drain.join().unwrap();
        assert!(
            read_in_time && passed,
            "the gauge did not read before the boundary"
        );
        assert!(before.is_empty());
        assert!(!out.status.success(), "{}\n{stderr}", text(&out).0);
        let why = "permission expired";
        assert!(stderr.contains(why), "{stderr}");
        assert!(!stderr.contains("pushed through"), "{stderr}");
        assert!(api.other_requests().is_empty(), "{stderr}");
    });
}

#[test]
fn lane_only_work_starts_and_claims_the_head_in_a_new_worktree() {
    let op = Operator::new(false, FILES);
    commit(&op.work, &[("new.txt", "main moved\n")], "Advance main");
    let mut claim = op.claim();
    claim["target"]["base"]["from"] = json!("preflight");
    let api = work_api(claim);
    let out = op.work(&api).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.workflow();
    assert_eq!(seen.len(), 3);
    let [start, claim, ask] = seen.as_slice() else {
        unreachable!()
    };
    assert_eq!(start.path, "/v1/epochs/demo/lanes/lane-a/starts");
    assert_eq!(claim.path, "/v1/epochs/demo/lanes/lane-a/claims");
    assert!(start.header("authorization").is_some());
    assert!(start.header("authorization") == claim.header("authorization"));
    assert_eq!(claim.json()["launch"], start.json()["launch"]);
    assert!(
        claim.json()["card"].is_null(),
        "the service chooses the head"
    );
    assert!(claim.json().get("base").is_none());
    assert!(ask.path.ends_with("/claim-operator/asks"));
    let work = op.clone_of(start);
    assert_eq!(
        sh(&work, &["config", "remote.origin.url"]),
        "git@github.com:o/r.git"
    );
    assert_eq!(sh(&work, &["branch", "--show-current"]), "card/demo/card-1");
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), op.base);
    assert_eq!(
        std::fs::read_to_string(work.join(".cm/packet-seen")).unwrap(),
        "Do the work.\n"
    );
}

#[test]
fn manual_card_starts_behind_the_head_or_takes_a_descendant() {
    for (requested, taken, kind) in [
        ("card-1", "card-1~review~1", "review"),
        ("card-1", "card-1~bug~1~review~1", "review"),
        ("CARD-1", "card-1~review~1", "review"),
        ("CARD-1~BUG~1", "card-1~bug~1~review~1", "review"),
        ("card-1", "card-1~bug~1", "bug"),
        ("card-1", "card-1~child", "work"),
        ("CARD-1", "card-1", "work"),
    ] {
        let op = Operator::new(false, FILES);
        let mut claim = reply(kind, "claim-operator", &op.base, FAR);
        claim["card"] = json!(taken);
        if kind == "review" {
            tool(&op.path("bin"), "harness", ACCEPT);
        }
        token(&op.tokens, "demo", "read", None);
        // A review of a commit reads its own card.
        let role = json!({"kind":"after","gate":"review","stage":1,"submission":1,"pin":1,
            "moves":0,"read":{"kind":"commit","commit":op.base}});
        let view = view_of(taken, role, &[]).to_string();
        let api = api(claim, move |req, _| match req.path.rsplit('/').next()? {
            "demand" => Some((200, demand(&["ahead", taken]))),
            "starts" => Some(started(req)),
            "result" => Some((200, receipt("judged"))),
            card if card == taken => Some((200, view.clone())),
            _ => None,
        });
        let out = op.work(&api).args(["--card", requested]).output().unwrap();
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{requested}: {stdout}\n{stderr}");
        assert!(stdout.contains(&format!("claimed {taken} ")), "{stdout}");
        let seen = api.other_requests();
        assert!(seen[0].path.ends_with("/starts"));
        assert!(seen[1].path.ends_with("/claims"));
        assert_eq!(seen[1].json()["card"], requested);
    }
}

#[test]
fn named_claim_help_explains_out_of_turn_work() {
    for verb in ["work", "claim"] {
        let out = cm_command().args([verb, "--help"]).output().unwrap();
        let help = text(&out)
            .0
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            help.contains("gate, bug or child card under it, in or out of turn"),
            "{help}"
        );
    }
}

#[test]
fn a_named_manual_claim_refusal_needs_no_demand_read() {
    for recorded in [false, true] {
        let op = Operator::new(false, FILES);
        token(&op.tokens, "demo", "run", None);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                started(req)
            } else {
                (409, problem("nothing_claimable", "nothing for card-2"))
            }
        });
        let mut command = op.work(&api);
        command.args(["--card", "card-2"]);
        if recorded {
            command.args(["--launch", "recorded"]);
        }
        let out = command.output().unwrap();
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("nothing claimable"), "{stdout}");
        let seen = api.other_requests();
        assert_eq!(seen.len(), if recorded { 1 } else { 2 });
        let claim = seen.last().unwrap();
        assert!(claim.path.ends_with("/claims"));
        assert!(!op.clone_of(claim).try_exists().unwrap());
    }
}

#[test]
fn an_adopting_lane_uses_the_pinned_base_and_submits_direct_without_the_flag() {
    let op = Operator::new(true, FILES);
    let granted = commit(&op.work, &[DIRECT_GRANT], "Grant direct commits");
    let mut claim = op.claim();
    claim["target"]["base"]["from"] = json!("preflight");
    let api = work_api(claim);
    tool(
        &op.path("bin"),
        "harness",
        r#"#!/bin/sh
set -eu
test -z "$(git branch --show-current)"
git rev-parse HEAD > .cm/worker-base
printf 'Updated\n' > src.txt
printf 'A rule\n' > recipe.md
printf '{"summary":"Update files","adopt":["rule/example=recipe.md"]}\n' > .cm/result.json
"#,
    );
    let work = op.path("nested/requested");
    let out = op.work(&api).arg("--worktree").arg(&work).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        std::fs::read_to_string(work.join(".cm/worker-base"))
            .unwrap()
            .trim(),
        op.base
    );
    let pushed = origin_main(&op.work);
    assert_eq!(sh(&work, &["rev-parse", &format!("{pushed}^")]), granted);
    assert_eq!(sh(&work, &["branch", "--show-current"]), "");
    assert!(sh(&work, &["branch", "--list", "card/*"]).is_empty());
    assert_eq!(api.admissions().len(), 1);
    let seen = api.other_requests();
    let sent = seen.last().unwrap();
    assert!(sent.path.ends_with("/result"));
    assert!(
        text(&out).0.contains("receipt.kind=submitted"),
        "{:?}",
        text(&out)
    );
    assert_eq!(sent.json()["revision"]["commit"], pushed);
    assert_eq!(
        sent.json()["adopts"][0]["reference"],
        format!("cmrn::rule/example@{pushed}")
    );
}

#[test]
fn an_adopting_lane_releases_before_checkout_or_harness_when_it_cannot_land() {
    for (files, pull, why) in [
        (FILES.to_vec(), None, "has no file .cm-direct.toml"),
        (
            [FILES, &[(".cm-direct.toml", "repository = 'o/other'\n")]].concat(),
            None,
            "o/other",
        ),
        (
            [FILES, &[DIRECT_GRANT]].concat(),
            Some(7),
            "pull request #7 requires branch work",
        ),
    ] {
        let op = Operator::new(true, &files);
        let mut claim = op.claim();
        if let Some(pull) = pull {
            claim["target"]["pull"] = json!(pull);
        }
        let api = work_api(claim);
        let out = op.work(&api).output().unwrap();
        assert!(!out.status.success(), "{:?}", text(&out));
        let seen = api.other_requests();
        assert_eq!(seen.len(), 3);
        assert!(seen[2].path.ends_with("/claim-operator/release"));
        assert!(seen[2].json().get("setup").is_none());
        assert!(
            seen[2].json()["reason"].as_str().unwrap().contains(why),
            "{:?}",
            text(&out)
        );
        let work = op.clone_of(&seen[0]);
        assert!(
            !work.join("src.txt").exists(),
            "checkout populated the new clone"
        );
        assert!(!work.join(".cm").exists(), "setup reached packet layout");
        assert!(sh(&work, &["branch", "--list", "card/*"]).is_empty());
    }
}

#[test]
fn a_direct_setup_reports_all_known_destination_conflicts() {
    let op = Operator::new(true, FILES);
    let other = op.path("other.git");
    sh(
        &op.work,
        &[
            "remote",
            "set-url",
            "--push",
            "origin",
            other.to_str().unwrap(),
        ],
    );
    let mut claim = op.claim();
    claim["target"]["pull"] = json!(7);
    let api = work_api(claim);
    let out = op
        .work(&api)
        .arg("--worktree")
        .arg(&op.work)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let sent = api.other_requests();
    assert_eq!(sent.len(), 3);
    assert!(sent[2].path.ends_with("/release"));
    let reason = sent[2].json()["reason"].as_str().unwrap().to_owned();
    for cause in [
        "has no file .cm-direct.toml",
        "pull request #7",
        "give origin one URL",
    ] {
        assert!(reason.contains(cause), "{reason}");
    }
    assert!(!op.work.join(".cm").exists());
    assert_eq!(sh(&op.work, &["branch", "--show-current"]), "main");
}

#[test]
fn configured_codex_exec_hands_cm_its_result_without_a_wrapper() {
    for output_flags in [
        "",
        r#","--output-last-message=.cm/result.json","--output-schema=.cm/result.schema.json""#,
    ] {
        let op = Operator::new(false, FILES);
        op.settings(&format!(
            r#"["codex","exec","--model","{{model}}","--effort","{{effort}}"{output_flags},"-"]"#
        ));
        tool(
            &op.path("bin"),
            "codex",
            r#"#!/bin/sh
set -eu
test "$1" = exec
shift
output=
schema=
while [ "$#" -gt 0 ]; do
    case "$1" in
    --output-last-message) test -z "$output"; output=$2; shift ;;
    --output-last-message=*) test -z "$output"; output=$1; output=$(printf '%s' "$output" | cut -d= -f2-) ;;
    --output-schema) test -z "$schema"; schema=$2; shift ;;
    --output-schema=*) test -z "$schema"; schema=$1; schema=$(printf '%s' "$schema" | cut -d= -f2-) ;;
    --model) test "$2" = test-model; shift ;;
    --effort) test "$2" = low; shift ;;
    -) test "$(cat)" = "Do the work." ;;
    *) exit 2 ;;
    esac
    shift
done
test "$output" = .cm/result.json
test "$schema" = .cm/result.schema.json && test -f "$schema"
printf '{"ask":"Written by Codex"}\n' > "$output"
"#,
        );
        let api = work_api(op.claim());
        let out = op.work(&api).output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let seen = api.workflow();
        assert_eq!(seen.len(), 3);
        assert!(seen[2].path.ends_with("/asks"), "{:?}", text(&out));
        assert_eq!(seen[2].json()["reason"], "Written by Codex");
    }
}

const REFUSAL: &str = r#"{ "type":"turn.failed", "error":{"message":"Invalid prompt: your prompt was flagged as potentially violating our usage policy. See details."} }"#;
const CYBERSECURITY_REFUSAL: &str = r#"{ "type":"turn.failed", "error":{"message":"This content was flagged for possible cybersecurity risk. See details."} }"#;

/// Run a configured Codex stand-in, checking the command and packet on every invocation.
fn codex_runs(op: &Operator, script: &str) -> (PathBuf, Request, usize) {
    codex_runs_with_env(op, script, &[])
}

fn codex_runs_with_env(
    op: &Operator,
    script: &str,
    env: &[(&str, &Path)],
) -> (PathBuf, Request, usize) {
    op.settings(r#"["codex","exec","--json","--model","{model}","-"]"#);
    tool(
        &op.path("bin"),
        "codex",
        &format!(
            r#"set -eu
test "$*" = "exec --output-last-message .cm/result.json --output-schema .cm/result.schema.json --json --model test-model -"
test "$(cat)" = "Do the work."
refusal='{REFUSAL}'
echo run >> .cm/runs
run=$(wc -l < .cm/runs)
test "$run" -le 2
{script}
exit 1"#
        ),
    );
    let api = work_api(op.claim());
    let out = op.work(&api).envs(env.iter().copied()).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let [start, claim, report]: [Request; 3] = api.workflow().try_into().unwrap();
    assert!(start.path.ends_with("/starts"));
    assert!(claim.path.ends_with("/claims"));
    let work = op.clone_of(&start);
    let runs = std::fs::read_to_string(work.join(".cm/runs"))
        .unwrap()
        .lines()
        .count();
    let spend = records(&op.tokens);
    assert_eq!(spend.len(), runs);
    let ids: std::collections::BTreeSet<_> = api
        .requests()
        .into_iter()
        .filter(|request| request.path.ends_with("/runs"))
        .map(|request| request.json()["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids.len(), runs);
    assert!(spend.iter().all(|r| r["launch"] == start.json()["launch"]));
    (work, report, runs)
}

#[test]
fn configured_codex_retries_with_the_same_login_and_only_project_instructions() {
    for (user, explicit) in [(".codex", false), (".codex", true), ("other", false)] {
        check_codex_retry(user, explicit);
    }
}

fn check_codex_retry(user: &str, explicit: bool) {
    let op = Operator::new(false, &[("AGENTS.md", "project")]);
    let home = op.path(user);
    let mut env = vec![("ORIGINAL_HOME", home.as_path())];
    if user != ".codex" {
        env.push(("CODEX_HOME", Path::new(user)));
    }
    let database = op.path("database");
    if explicit {
        std::fs::create_dir(&database).unwrap();
        env.push(("CODEX_SQLITE_HOME", &database));
    }
    let expected = if explicit { &database } else { &home };
    env.push(("EXPECTED_DATABASE", expected));
    std::fs::create_dir(&home).unwrap();
    for file in [
        "AGENTS.md",
        "AGENTS.override.md",
        "auth.json",
        "auth.lock",
        "test.config.toml",
    ] {
        std::fs::write(home.join(file), "original").unwrap();
    }
    for dir in ["skills", "rules"] {
        std::fs::create_dir(home.join(dir)).unwrap();
    }
    let (_, report, runs) = codex_runs_with_env(
        &op,
        r#"
test "$(cat AGENTS.md)" = project
test ! -e "$CODEX_HOME/AGENTS.md"
test ! -e "$CODEX_HOME/AGENTS.override.md"
for file in auth.json auth.lock test.config.toml skills rules; do
    test "$CODEX_HOME/$file" -ef "$ORIGINAL_HOME/$file"
done
echo "$CODEX_HOME" >> "$HOME/homes"
test "$CODEX_SQLITE_HOME" -ef "$EXPECTED_DATABASE"
# Codex records the path through the private home, including on the initial scan.
python3 - "$run" "$CODEX_SQLITE_HOME" "$CODEX_HOME" <<'PYTHON'
import sqlite3, sys
from pathlib import Path

database = Path(sys.argv[2])
assert database.is_absolute()
with sqlite3.connect(database / 'state_5.sqlite') as db:
    if int(sys.argv[1]) == 1:
        journal = Path(sys.argv[3]).resolve() / 'sessions/rollout.jsonl'
        journal.write_text('history')
        db.execute('CREATE TABLE threads (rollout_path TEXT)')
        db.execute('INSERT INTO threads VALUES (?), (?)', (str(journal), 'another/launch'))
    else:
        paths = db.execute('SELECT rollout_path FROM threads ORDER BY rowid').fetchall()
        assert Path(paths[0][0]).read_text() == 'history'
        assert paths[1][0] == 'another/launch'
PYTHON
if test "$run" -eq 1; then
    echo indexed > "$CODEX_SQLITE_HOME/marker"
    # Codex replaces the resolved file on refresh.
    echo renewed > "$HOME/replacement"
    mv "$HOME/replacement" "$(readlink "$CODEX_HOME/auth.json")"
    echo retry > "$CODEX_HOME/AGENTS.md"
    echo "$refusal"
else
    test "$(cat "$CODEX_SQLITE_HOME/marker")" = indexed
    test ! -e "$(head -n 1 "$HOME/homes")"
    test "$(cat "$CODEX_HOME/auth.json")" = renewed
    echo '{"ask":"done"}' > .cm/result.json
    exit 0
fi"#,
        &env,
    );
    assert_eq!(runs, 2);
    assert_eq!(report.json()["reason"], "done");
    let read = |file: &str| std::fs::read_to_string(home.join(file)).unwrap();
    assert_eq!(read("AGENTS.md"), "original");
    assert_eq!(read("auth.json"), "renewed\n");
    let homes = std::fs::read_to_string(op.path("homes")).unwrap();
    let homes: [&str; 2] = homes.lines().collect::<Vec<_>>().try_into().unwrap();
    assert_ne!(homes[0], homes[1]);
    for path in homes {
        assert!(!Path::new(path).exists());
    }
}

#[test]
fn codex_refusal_retries_in_place_only_without_a_valid_result() {
    for (expected, refusal, finish) in [
        (2, REFUSAL, r#"echo '{"type":"turn.completed"}'; exit 0"#),
        (1, REFUSAL, r#"echo "$refusal""#),
        (2, REFUSAL, r#"echo "$refusal""#),
        (1, CYBERSECURITY_REFUSAL, r#"echo "$refusal""#),
        (2, CYBERSECURITY_REFUSAL, r#"echo "$refusal""#),
    ] {
        let op = Operator::new(false, FILES);
        forge(op.dir.path(), OPENS_ONE);
        let (work, sent, runs) = codex_runs(
            &op,
            &format!(
                r#"refusal='{refusal}'
if test "$run" -eq 1; then echo retained > src.txt; fi
if test "$run" -eq {expected}; then
    test "$(cat src.txt)" = retained
    echo '{{"summary":"Keep the edit"}}' > .cm/result.json
    {finish}
else
    echo "$refusal"
fi"#
            ),
        );
        assert_eq!(runs, expected);
        assert!(sent.path.ends_with("/claim-operator/result"));
        let body = sent.json();
        let head = body["revision"]["head"].as_str().unwrap();
        assert_eq!(sh(&work, &["show", &format!("{head}:src.txt")]), "retained");
    }
}

#[test]
fn two_codex_refusals_ask_once_with_the_last_raw_line() {
    check_two_codex_refusals(REFUSAL, REFUSAL, "incomplete");
    check_two_codex_refusals(REFUSAL, CYBERSECURITY_REFUSAL, "");
}

#[test]
fn two_codex_cybersecurity_refusals_keep_the_claim_and_edits() {
    check_two_codex_refusals(CYBERSECURITY_REFUSAL, CYBERSECURITY_REFUSAL, "");
}

fn check_two_codex_refusals(first: &str, last: &str, initial_result: &str) {
    let op = Operator::new(false, FILES);
    let first_line = first.replace("details", "first");
    let (work, sent, runs) = codex_runs(
        &op,
        &format!(
            r#"
echo "$TMPDIR" >> .cm/temps
if test "$run" -eq 1; then
    echo retained > src.txt
    printf '%s' '{initial_result}' > .cm/result.json
    echo '{first_line}'
else
    test "$(cat src.txt)" = retained
    : > .cm/result.json
    printf '%s' '{last}'
fi"#
        ),
    );
    assert_eq!(runs, 2, "reported {}", sent.path);
    assert_eq!(
        std::fs::read_to_string(work.join("src.txt")).unwrap(),
        "retained\n"
    );
    let temps = std::fs::read_to_string(work.join(".cm/temps")).unwrap();
    let temps: Vec<_> = temps.lines().map(Path::new).collect();
    assert_eq!(temps.len(), 2);
    assert_ne!(temps[0], temps[1]);
    assert!(temps.iter().all(|p| !p.try_exists().unwrap()));
    assert!(sent.path.ends_with("/claim-operator/asks"));
    let rows = attempts(&op.tokens.join("state"));
    assert_eq!(rows.len(), 2);
    let first = rows.iter().find(|r| r["retry_of"].is_null()).unwrap();
    let second = rows
        .iter()
        .find(|r| r["retry_of"] == first["attempt"])
        .unwrap();
    assert_ne!(first["attempt"], second["attempt"]);
    assert_eq!(first["launch"], second["launch"]);
    assert!(rows.iter().all(|r| r["outcome"] == json!({"exit":1})));
    let body = sent.json();
    let reason = body["reason"].as_str().unwrap();
    assert_eq!(reason.lines().last(), Some(last));
    assert!(!reason.contains(&first_line), "{reason}");
    for fact in [
        "provider refused twice",
        "codex-exec",
        "test-model",
        work.to_str().unwrap(),
        "Only the owner may release, change or drop the card",
    ] {
        assert!(reason.contains(fact), "{reason}");
    }
}

#[test]
fn a_codex_refusal_event_from_another_harness_releases() {
    let op = Operator::new(false, FILES);
    let profile = op.claude();
    op.gauge("claude:testing", Some(&profile), &weekly(0, None));
    tool(
        &op.path("bin"),
        "harness",
        &format!("echo '{REFUSAL}'\nexit 1"),
    );
    let api = work_api(op.claim());
    let out = op.work(&api).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(records(&op.tokens).len(), 1);
    assert!(api.workflow()[2].path.ends_with("/claim-operator/release"));
}

#[test]
fn only_the_final_codex_refusal_counts_on_either_run() {
    for (expected, earlier) in [
        (2, REFUSAL),
        (1, REFUSAL),
        (2, CYBERSECURITY_REFUSAL),
        (1, CYBERSECURITY_REFUSAL),
    ] {
        let op = Operator::new(false, FILES);
        let (_, sent, runs) = codex_runs(
            &op,
            &format!(
                r#"echo '{earlier}'
if test "$run" -eq {expected}; then
    echo '{{"type":"item.completed","item":{{"type":"agent_message","text":"Invalid prompt: your prompt was flagged as potentially violating our usage policy"}}}}'
    echo '{{"type":"item.completed","item":{{"type":"command_execution","aggregated_output":"Invalid prompt: your prompt was flagged as potentially violating our usage policy"}}}}'
    printf '%s' '{{"type":"turn.failed","error":{{"message":"another failure"}}}}'
fi"#
            ),
        );
        assert_eq!(runs, expected);
        assert!(sent.path.ends_with("/claim-operator/release"));
        assert!(
            sent.json()["reason"]
                .as_str()
                .unwrap()
                .contains("command failed")
        );
    }
}

#[test]
fn a_restarted_launch_reuses_its_unchecked_clone_without_reading_demand() {
    let op = Operator::new(false, FILES);
    token(&op.tokens, "demo", "run", None);
    let mut claim = op.claim();
    claim["repeated"] = json!(true);
    let view = op.card_files("o/r");
    let api = StandIn::start(move |req, n| match n {
        0 => started(req),
        1 => (409, problem("no_base", "a work card needs a base")),
        2 => (200, queue("lane-a", &["card-1"])),
        3 => (200, view.clone()),
        4 => (503, problem("store", "claim reply was lost")),
        5 => (200, claim.to_string()),
        _ => (200, receipt("asked")),
    });
    let out = op
        .work(&api)
        .args(["--card", "card-1"])
        .env("CM_PATIENCE_SECONDS", "0")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let seen = api.other_requests();
    assert_eq!(seen.len(), 5, "{:?}", text(&out));
    let start = &seen[0];
    let launch = start.json()["launch"].as_str().unwrap().to_owned();
    let work = op.clone_of(start);
    assert!(work.join(".git").is_dir());
    assert!(!work.join("src.txt").exists());
    assert!(text(&out).1.contains(&launch));
    let tip = commit(&op.work, &[("new.txt", "main moved\n")], "Advance main");
    let out = op
        .work(&api)
        .args(["--launch", &launch, "--card", "card-1"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.workflow();
    assert_eq!(seen.len(), 7);
    assert_eq!(seen[4].path, seen[5].path);
    assert_eq!(seen[4].json()["launch"], seen[5].json()["launch"]);
    assert_eq!(seen[4].json()["card"], seen[5].json()["card"]);
    assert_eq!(seen[4].json()["base"], op.base);
    assert_eq!(seen[5].json()["base"], tip);
    assert!(seen[6].path.ends_with("/asks"));
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), op.base);
}

#[test]
fn a_configured_retry_gauges_once_across_claim_retries_and_runs_direct() {
    let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
    op.settings(r#"["adopting harness"]"#);
    let profile = op.claude();
    op.gauge("claude:testing", Some(&profile), &weekly(0, None));
    token(&op.tokens, "demo", "run", None);
    tool(
        &op.path("bin"),
        "adopting harness",
        r#"set -eu
test -z "$(git branch --show-current)"
echo ran >> "$HOME/harness-calls"
test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-testing"
test -z "${CODEX_SQLITE_HOME+x}"
printf 'A rule\n' > recipe.md
printf '{"summary":"Add a rule","adopt":["rule/example=recipe.md"]}\n' > .cm/result.json
"#,
    );
    let claim = op.claim();
    let store = std::sync::Mutex::new(Store::default());
    let api = StandIn::start(move |req, n| match n {
        0 => started(req),
        1 => (503, problem("store", "claim reply was lost")),
        2 => (503, problem("store", "claim reply was lost again")),
        3 => (200, claim.to_string()),
        _ => store
            .lock()
            .unwrap()
            .answer(req)
            .unwrap_or_else(|| (200, receipt("released"))),
    });
    let work = op.path("new checkout");
    let out = op
        .work(&api)
        .args(["--card", "card-1", "--worktree"])
        .arg(&work)
        .env("CM_PATIENCE_SECONDS", "0")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let seen = api.other_requests();
    assert_eq!(seen.len(), 2);
    assert!(!work.exists(), "cloned before its claim");
    let started = seen[0].json();
    let launch = started["launch"].as_str().unwrap();
    let retry = retry_line(&out);
    assert_eq!(
        std::fs::read_to_string(op.path("gauge-calls"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    let out = op.retry(&api, &retry);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(sh(&work, &["branch", "--list", "card/*"]).is_empty());
    assert_eq!(api.admissions().len(), 2);
    let seen = api.other_requests();
    assert_eq!(seen[1].path, seen[2].path);
    assert!(seen[1].path.ends_with("/claims"));
    assert_eq!(seen[1].json()["launch"], launch);
    assert_eq!(seen[1].json(), seen[2].json());
    assert_eq!(seen[2].path, seen[3].path);
    assert_eq!(seen[2].json(), seen[3].json());
    assert_eq!(
        std::fs::read_to_string(op.path("harness-calls")).unwrap(),
        "ran\n"
    );
    let result = seen.last().unwrap();
    assert!(result.path.ends_with("/result"));
    assert_eq!(result.json()["revision"]["commit"], origin_main(&op.work));
    assert!(result.json()["adopts"][0]["reference"].is_string());
    let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
    assert_eq!(calls.lines().count(), 2, "{calls}");
    assert!(text(&out).0.contains("receipt.kind=submitted"));
    assert!(retry.contains(&format!("--launch {launch}")), "{retry}");
    assert!(
        retry.contains(&format!("--worktree '{}'", work.display())),
        "{retry}"
    );
    assert!(
        retry.contains(&format!(
            "--lanes {}",
            op.path("config/cm/lanes.toml").display()
        )),
        "{retry}"
    );
    assert!(retry.ends_with("--card card-1"), "{retry}");
}

#[test]
fn printed_retry_checks_the_current_logins_and_harness() {
    let op = Operator::new(false, FILES);
    let profile = op.claude();
    op.gauge("claude:testing", Some(&profile), &weekly(0, None));
    let claim = op.claim();
    let api = StandIn::start(move |req, n| match n {
        0 => started(req),
        1 => (503, problem("store", "claim reply was lost")),
        2 => (200, claim.to_string()),
        _ => (200, receipt("asked")),
    });
    let lanes = op.path("worker lanes.toml");
    let settings = op.path("worker settings.toml");
    std::fs::rename(op.path("config/cm/lanes.toml"), &lanes).unwrap();
    std::fs::rename(op.path("config/cm/settings.toml"), &settings).unwrap();
    let table = std::fs::read_to_string(&lanes).unwrap();
    let config = std::fs::read_to_string(&settings).unwrap();
    let out = op
        .work(&api)
        .arg("--lanes")
        .arg(&lanes)
        .arg("--settings")
        .arg(&settings)
        .env("CM_PATIENCE_SECONDS", "0")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let retry = retry_line(&out);
    let seen = api.other_requests();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].path.ends_with("/starts"));
    assert!(seen[1].path.ends_with("/claims"));
    assert_eq!(seen[0].json()["launch"], seen[1].json()["launch"]);
    // Its clone goes beside the settings it was given, not the config's.
    let launch = seen[0].json()["launch"].as_str().unwrap().to_owned();
    let work = op.path("trees.noindex/lane-a").join(launch);
    let other = op.path(".claude-other");
    std::fs::create_dir(&other).unwrap();
    let reset = stamp(time::OffsetDateTime::now_utc() + time::Duration::hours(1));
    for (account, dir, harness, name) in [
        ("claude:other", Some(&other), "claude-print", "other"),
        ("codex", None, "codex-exec", "testing"),
        ("claude:testing", Some(&profile), "claude-print", "testing"),
    ] {
        std::fs::write(&lanes, table.replace("claude-print", harness)).unwrap();
        std::fs::write(
            &settings,
            config
                .replace("claude-print", harness)
                .replace("testing", name),
        )
        .unwrap();
        op.gauge(
            account,
            dir.map(PathBuf::as_path),
            &weekly(99, Some(&reset)),
        );
        let out = op.retry(&api, &retry);
        let err = text(&out).1;
        assert!(!out.status.success(), "{err}");
        assert!(
            err.contains(&format!("{account} weekly gauge: 99% weekly")),
            "{err}"
        );
        assert_eq!(api.other_requests().len(), 2);
        assert!(!work.join(".cm").exists());
    }
    std::fs::write(&settings, config).unwrap();
    api.on_quota(|req, _| {
        (
            200,
            if req.method == "GET" {
                quota::accounts(&["claude:testing"])
            } else {
                quota::grant("claude:testing", u64::MAX)
            },
        )
    });
    let out = op.retry(&api, &retry);
    assert!(out.status.success(), "{:?}", text(&out));

    let seen = api.workflow();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[2].path, seen[1].path);
    assert_eq!(seen[2].json(), seen[1].json());
    assert!(seen[3].path.ends_with("/asks"));
    assert!(work.join(".cm/packet-seen").is_file());
    let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
    assert_eq!(calls.lines().count(), 9, "{calls}");
}

#[test]
fn a_given_command_keeps_the_callers_profile_and_adopts_in_either_checkout() {
    for missing in [false, true] {
        let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
        op.claude();
        let api = work_api(op.claim());
        let work = if missing {
            op.path("missing")
        } else {
            op.work.clone()
        };
        tool(
            &op.path("bin"),
            "codex",
            r#"
set -eu
test -z "$(git branch --show-current)"
test "$CODEX_HOME" = "$HOME/caller"
test -z "${CODEX_SQLITE_HOME+x}"
printf '%s\n' "$CLAUDE_CONFIG_DIR" > .cm/profile
printf 'A rule\n' > recipe.md
printf '{"summary":"Add a rule","adopt":["rule/example=recipe.md"]}\n' > .cm/result.json
"#,
        );
        let out = op
            .work(&api)
            .args(["--launch", "recorded", "--worktree"])
            .arg(&work)
            .args(["--", "codex", "exec", "-"])
            .env("CODEX_HOME", op.path("caller"))
            .env("CLAUDE_CONFIG_DIR", "caller")
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            std::fs::read_to_string(work.join(".cm/profile")).unwrap(),
            "caller\n"
        );
        assert_eq!(
            std::fs::read_to_string(op.path("gauge-calls")).unwrap(),
            "usage --provider codex --json\n"
        );
        let seen = api.other_requests();
        assert!(seen[0].path.ends_with("/claims"));
        assert_eq!(seen[0].json()["launch"], "recorded");
        let result = seen.last().unwrap();
        assert!(result.path.ends_with("/result"), "{:?}", text(&out));
        assert_eq!(result.json()["revision"]["commit"], origin_main(&op.work));
    }
}

#[test]
fn a_recorded_manual_command_checks_adoption_before_running_in_an_existing_checkout() {
    let op = Operator::new(true, FILES);
    let api = work_api(op.claim());
    let out = op
        .work(&api)
        .args(["--launch", "recorded", "--card", "card-1", "--worktree"])
        .arg(&op.work)
        .args(["--", "harness"])
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("has no file .cm-direct.toml"));
    let seen = api.other_requests();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].path.ends_with("/claims"));
    assert!(seen[1].path.ends_with("/release"));
    assert!(!op.work.join(".cm").exists());
    assert!(sh(&op.work, &["branch", "--list", "card/*"]).is_empty());
    assert!(!op.path("gauge-calls").exists());
}

#[test]
fn a_loop_worker_can_still_land_direct_when_the_claim_names_a_pull() {
    let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
    tool(
        &op.path("bin"),
        "codex",
        r#"printf 'change\n' > src.txt; printf '{"summary":"Change the file"}\n' > .cm/result.json"#,
    );
    let mut claim = op.claim();
    claim["target"]["pull"] = json!(7);
    let api = work_api(claim);
    let out = op
        .work(&api)
        .env("CM_RUN_WORKER_LAUNCH", "recorded")
        .args([
            "--runner-kit",
            r#"{"harness":"codex-exec","model":"test-model","effort":"low"}"#,
        ])
        .arg("--setup-status")
        .arg(op.path("recorded.setup.json"))
        .args([
            "--launch",
            "recorded",
            "--card",
            "card-1",
            "--direct",
            "--worktree",
        ])
        .arg(&op.work)
        .args(["--", "codex"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.workflow();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].path.ends_with("/result"));
    assert_eq!(seen[1].json()["revision"]["commit"], origin_main(&op.work));
    assert!(!op.path("gauge-calls").exists());
}

#[test]
fn a_pinned_direct_checkout_cannot_report_a_commit_main_held_before_the_claim() {
    for new_checkout in [false, true] {
        let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
        let tip = commit(
            &op.work,
            &[("recipe.md", "Before the claim\n")],
            "Advance main",
        );
        let mut claim = op.claim();
        claim["target"]["base"]["from"] = json!("preflight");
        let api = work_api(claim);
        let work = if new_checkout {
            op.path("new checkout")
        } else {
            op.work.clone()
        };
        let mut child = op
            .work(&api)
            .args(["--launch", "recorded", "--worktree"])
            .arg(&work)
            .args([
                "--",
                "sh",
                "-c",
                "git rev-parse HEAD > .cm/worker-base; exec sleep 30",
            ])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait_for_worker(&mut child, &work.join(".cm/worker-base"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), op.base);
        assert_eq!(sh(&work, &["branch", "--show-current"]), "");

        let out = op
            .cmd(&api)
            .args(["submit", "--worktree"])
            .arg(&work)
            .args([
                "--launch",
                "recorded",
                "--commit",
                &tip,
                "--adopt",
                "rule/example=recipe.md",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(
            text(&out)
                .1
                .contains(&format!("is not beyond main's {tip}"))
        );
        let empty = op
            .cmd(&api)
            .args(["submit", "--worktree"])
            .arg(&work)
            .args(["--launch", "recorded", "--summary", "Empty worktree"])
            .output()
            .unwrap();
        assert!(!empty.status.success(), "{:?}", text(&empty));
        assert!(
            text(&empty)
                .1
                .contains("the worktree has no commit beyond origin/main to submit")
        );
        let seen = api.other_requests();
        assert_eq!(seen.len(), 1, "{:?}", text(&out));
        assert!(seen[0].path.ends_with("/claims"));
    }
}

#[test]
fn direct_work_reads_base_after_start_and_keeps_it_as_the_submission_floor() {
    for missing in [false, true] {
        let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
        let source = op.work.clone();
        op.settings(r#"["sh", "-c", "echo ready > .cm/worker-ran; exec sleep 30"]"#);
        let advance = op.path("new-tip");
        let tip_file = advance.clone();
        let mut claim = op.claim();
        claim["target"]["base"]["from"] = json!("preflight");
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                let tip = commit(
                    &source,
                    &[("recipe.md", "Before the claim\n")],
                    "Advance main",
                );
                std::fs::write(&tip_file, tip).unwrap();
                started(req)
            } else {
                (200, claim.to_string())
            }
        });
        let work = if missing {
            op.path("new checkout")
        } else {
            op.work.clone()
        };
        let mut child = op
            .work(&api)
            .arg("--worktree")
            .arg(&work)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        wait_for_worker(&mut child, &work.join(".cm/worker-ran"));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), op.base);
        assert!(sh(&work, &["branch", "--show-current"]).is_empty());
        let tip = std::fs::read_to_string(advance).unwrap();
        let seen = api.other_requests();
        assert_eq!(seen.len(), 2);
        let base = seen[1].json().get("base").cloned();
        assert_eq!(base, (!missing).then(|| json!(tip)));
        let start = seen[0].json();
        let launch = start["launch"].as_str().unwrap();
        let out = op
            .cmd(&api)
            .args(["submit", "--worktree"])
            .arg(&work)
            .args([
                "--launch",
                launch,
                "--commit",
                &tip,
                "--adopt",
                "rule/example=recipe.md",
            ])
            .output()
            .unwrap();
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(
            text(&out)
                .1
                .contains(&format!("is not beyond main's {tip}"))
        );
        assert_eq!(api.other_requests().len(), 2);
    }
}

#[test]
fn direct_work_rechecks_the_grant_on_main_after_the_claim_reply() {
    for missing in [false, true] {
        let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
        let source = op.work.clone();
        let claim = op.claim();
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                started(req)
            } else if req.path.ends_with("/claims") {
                sh(&source, &["rm", DIRECT_GRANT.0]);
                commit(&source, &[], "Revoke direct commits");
                (200, claim.to_string())
            } else {
                (200, receipt("released"))
            }
        });
        let work = if missing {
            op.path("new checkout")
        } else {
            op.work.clone()
        };
        let out = op.work(&api).arg("--worktree").arg(&work).output().unwrap();
        assert!(!out.status.success(), "{:?}", text(&out));
        assert!(text(&out).1.contains("has no file .cm-direct.toml"));
        assert!(!work.join(".cm/packet-seen").exists());
        assert!(sh(&work, &["branch", "--list", "card/*"]).is_empty());
        let seen = api.other_requests();
        assert_eq!(seen.len(), 3);
        assert!(seen[2].path.ends_with("/release"));
    }
}

#[test]
fn a_lost_start_reply_reuses_the_launch_and_an_idle_lane_runs_no_harness() {
    let op = Operator::new(false, FILES);
    let api = StandIn::start(|req, n| match n {
        0 => (503, problem("store", "start reply was lost")),
        1 => started(req),
        _ => (409, problem("nothing_claimable", "the lane is idle")),
    });
    let out = op
        .work(&api)
        .env("CM_PATIENCE_SECONDS", "5")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).0.contains("nothing claimable"));
    let seen = api.other_requests();
    assert_eq!(seen.len(), 3);
    assert!(seen[0].path.ends_with("/starts"));
    assert_eq!(seen[0].path, seen[1].path);
    assert_eq!(seen[0].json(), seen[1].json());
    assert!(seen[2].path.ends_with("/claims"));
    assert_eq!(seen[2].json()["launch"], seen[0].json()["launch"]);
    assert!(!op.clone_of(&seen[0]).try_exists().unwrap());
}

#[test]
fn idle_claims_remove_only_new_clones() {
    check_unclaimed(
        (409, problem("nothing_claimable", "idle")),
        "nothing claimable",
    );
}

#[test]
fn capped_claims_remove_only_new_clones() {
    let capped = json!({"kind": "capped", "repeated": false, "bugs": ["bug-1"]});
    check_unclaimed((200, capped.to_string()), "attempt cap, filed bug-1");
}

const VIEW: &str = "/v1/epochs/demo/cards/card-1";
const QUEUE: &str = "/v1/epochs/demo/lanes/lane-a/queue";

fn with_client_base(
    view: String,
    answer: impl Fn(&Request) -> (u16, String) + Send + 'static,
) -> StandIn {
    StandIn::start(move |req, _| {
        if req.path.ends_with("/starts") {
            started(req)
        } else if req.path == VIEW {
            (200, view.clone())
        } else if req.path == QUEUE {
            (200, queue("lane-a", &["card-1"]))
        } else if req.json().get("base").is_none() {
            (409, problem("no_base", "a work card needs a base"))
        } else {
            answer(req)
        }
    })
}

fn check_unclaimed(answer: (u16, String), message: &str) {
    let op = Operator::new(false, FILES);
    let view = op.card_files("o/r");
    let local = op.work.join("src.txt");
    std::fs::write(&local, "local edits").unwrap();
    let answer = answer.clone();
    let api = with_client_base(view, move |_| answer.clone());
    for existing in [true, false] {
        let mut cmd = op.work(&api);
        cmd.args(["--card", "card-1"]);
        if existing {
            cmd.arg("--worktree").arg(&op.work);
        }
        let out = cmd.output().unwrap();
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains(message), "{stdout}");
        assert_eq!(std::fs::read_to_string(&local).unwrap(), "local edits");
        assert_eq!(sh(&op.work, &["rev-parse", "HEAD"]), op.base);
        let mut seen = api.other_requests();
        seen.retain(|req| req.path != VIEW && req.path != QUEUE);
        let claim = seen.last().unwrap();
        assert!(claim.path.ends_with("/claims"));
        assert_eq!(claim.json()["base"], op.base);
        if !existing {
            let first = &seen[seen.len() - 2];
            assert!(first.path.ends_with("/claims"));
            assert_eq!(first.json()["launch"], claim.json()["launch"]);
            assert!(first.json().get("base").is_none());
            assert!(!op.clone_of(claim).try_exists().unwrap());
        }
    }
}

#[test]
fn an_idle_claim_leaves_a_replaced_or_populated_checkout_alone() {
    for replace in [true, false] {
        let op = Operator::new(false, FILES);
        let work = op.path(&format!("{TREES}/recorded"));
        let dir = work.clone();
        let view = op.card_files("o/r");
        let api = with_client_base(view, move |_| {
            if replace {
                std::fs::rename(&dir, dir.with_file_name("moved")).unwrap();
                std::fs::create_dir_all(dir.join(".git")).unwrap();
            } else {
                std::fs::write(dir.join("local"), "local edits").unwrap();
            }
            (409, problem("nothing_claimable", "idle"))
        });
        let out = op
            .work(&api)
            .args(["--launch", "recorded"])
            .output()
            .unwrap();
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("nothing claimable"));
        assert!(stderr.contains("could not remove unused clone"), "{stderr}");
        assert!(stderr.contains(&format!("{TREES}/recorded")), "{stderr}");
        assert!(work.join(".git").is_dir());
        if !replace {
            assert_eq!(
                std::fs::read_to_string(work.join("local")).unwrap(),
                "local edits"
            );
        }
    }
}

#[test]
fn overlapping_retries_cannot_claim_a_clone_still_subject_to_cleanup() {
    let op = Operator::new(false, FILES);
    let view = op.card_files("o/r");
    let (finish, wait) = std::sync::mpsc::channel();
    let api = with_client_base(view, move |_| {
        wait.recv_timeout(std::time::Duration::from_secs(20))
            .unwrap();
        (409, problem("nothing_claimable", "idle"))
    });
    let log = op.path("start.log");
    let child = op
        .work(&api)
        .args(["--card", "card-1"])
        .stderr(std::fs::File::create(&log).unwrap())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_for(10, || api
        .requests()
        .iter()
        .any(
            |req| req.path.ends_with("/claims") && req.json().get("base").is_some()
        )));
    let retry = std::fs::read_to_string(log)
        .unwrap()
        .lines()
        .find(|line| line.starts_with("cm --epoch"))
        .unwrap()
        .to_owned();
    // A second server can answer the retry while the first reply is delayed.
    let other = StandIn::start(|_, _| (503, problem("store", "lost reply")));
    let out = op
        .command(&other, "sh")
        .args(["-c", &retry])
        .env("CM_PATIENCE_SECONDS", "0")
        .output()
        .unwrap();
    let start = &api.other_requests()[0];
    let dir = op.clone_of(start);
    let hand = op
        .cmd(&other)
        .args(["claim", "--lane", "lane-a", "--launch"])
        .arg(start.json()["launch"].as_str().unwrap())
        .args(["--card", "card-1", "--worktree"])
        .arg(&dir)
        .env("CM_PATIENCE_SECONDS", "0")
        .output()
        .unwrap();
    finish.send(()).unwrap();
    let idle = child.wait_with_output().unwrap();
    assert!(idle.status.success(), "{:?}", text(&idle));
    assert!(
        other.requests().is_empty(),
        "retry dispatched before cleanup"
    );
    for refused in [out, hand] {
        assert!(
            !refused.status.success() && text(&refused).1.contains("in use"),
            "{:?}",
            text(&refused)
        );
    }
    assert!(!dir.exists());
    let out = op.retry(&work_api(op.claim()), &retry);
    assert!(out.status.success(), "{:?}", text(&out));
}

#[test]
fn interrupted_removal_leaves_the_launch_path_ready_for_retry() {
    use std::os::unix::fs::PermissionsExt;

    let op = Operator::new(false, FILES);
    let view = op.card_files("o/r");
    let root = op.path(TREES);
    let clones = root.clone();
    let api = with_client_base(view, move |req| {
        // Stop recursive removal inside .git, without racing the unlink calls.
        let git = clones
            .join(req.json()["launch"].as_str().unwrap())
            .join(".git");
        std::fs::set_permissions(git, std::fs::Permissions::from_mode(0o555)).unwrap();
        (409, problem("nothing_claimable", "idle"))
    });
    let out = op.work(&api).args(["--card", "card-1"]).output().unwrap();
    let dir = op.clone_of(&api.other_requests()[0]);
    let left = std::fs::read_dir(root)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    std::fs::set_permissions(left.join(".git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(
        !dir.try_exists().unwrap(),
        "partial removal at {}",
        dir.display()
    );
    assert!(
        text(&out).1.contains(&left.display().to_string()),
        "{:?}",
        text(&out)
    );
    let out = op.retry(&work_api(op.claim()), &retry_line(&out));
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(dir.join(".cm/packet-seen").is_file());
}

#[test]
fn the_printed_retry_finishes_unanswered_starts_and_claims_and_keeps_a_clone() {
    // Lose the start, the first claim, or the second claim after no_base, the only one with a
    // clone.
    for lost in [0, 1, 4] {
        let op = Operator::new(false, FILES);
        let view = op.card_files("o/r");
        let api = StandIn::start(move |req, n| {
            if n == lost {
                (503, problem("store", "lost reply"))
            } else if req.path == VIEW {
                (200, view.clone())
            } else if req.path == QUEUE {
                (200, queue("lane-a", &["card-1"]))
            } else if req.path.ends_with("/starts") {
                started(req)
            } else if req.json().get("base").is_none() {
                (409, problem("no_base", "a work card needs a base"))
            } else {
                (409, problem("nothing_claimable", "idle"))
            }
        });
        let out = op
            .work(&api)
            .args(["--card", "card-1"])
            .env("CM_PATIENCE_SECONDS", "0")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{lost}: {:?}", text(&out));
        let seen = api.other_requests();
        assert_eq!(seen.len(), lost + 1);
        let start = &seen[0];
        let dir = op.clone_of(start);
        let cloned = lost == 4;
        assert_eq!(dir.join(".git").is_dir(), cloned);
        let retry = retry_line(&out);
        let body = start.json();
        let launch = body["launch"].as_str().unwrap();
        assert!(
            retry.contains(&format!("--worktree {} ", dir.display())),
            "{retry}"
        );
        let marker = dir.join(".git/kept");
        if cloned {
            std::fs::write(&marker, "original").unwrap();
        }
        let out = op.retry(&api, &retry);
        assert!(out.status.success(), "{lost}: {:?}", text(&out));
        assert!(text(&out).0.contains("nothing claimable"));
        let seen = api.other_requests();
        let claim = seen.last().unwrap();
        assert_eq!(claim.json()["launch"], launch);
        assert_eq!(claim.json()["base"], op.base);
        if cloned {
            assert_eq!(std::fs::read_to_string(marker).unwrap(), "original");
        } else {
            assert!(!dir.exists());
        }
    }
}

#[test]
fn a_recorded_branch_checkout_is_refused_if_it_now_needs_direct_commits() {
    let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
    let mut claim = op.claim();
    claim["repeated"] = json!(true);
    let api = work_api(claim);
    let out = op
        .cmd(&api)
        .args([
            "claim",
            "--launch",
            "recorded",
            "--lane",
            "lane-a",
            "--card",
            "card-1",
            "--worktree",
        ])
        .arg(&op.work)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let out = op
        .work(&api)
        .args(["--launch", "recorded", "--worktree"])
        .arg(&op.work)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("this launch has a branch checkout"));
    assert!(!op.work.join(".cm/packet-seen").exists());
    let seen = api.other_requests();
    assert_eq!(seen.len(), 3);
    assert!(seen[2].path.ends_with("/release"));
}

#[test]
fn invalid_runner_settings_leave_no_start_and_a_failed_clone_gives_the_claim_back() {
    let op = Operator::new(false, FILES);
    let api = work_api(op.claim());
    let settings = op.path("config/cm/settings.toml");
    std::fs::write(&settings, "").unwrap();
    let out = op.work(&api).output().unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let err = text(&out).1;
    assert!(err.contains("has no command"), "{err}");
    assert!(api.requests().is_empty());

    op.settings(r#"["harness"]"#);
    std::fs::remove_file(op.path("github/o/r.git")).unwrap();
    let work = op.path("worktree");
    let out = op.work(&api).arg("--worktree").arg(&work).output().unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let failed = "could not prepare repository o/r from \"git@github.com:o/r.git\": git clone";
    assert!(text(&out).1.contains(failed), "{:?}", text(&out));
    assert!(!work.exists());
    let seen = api.workflow();
    assert_eq!(seen.len(), 3);
    assert!(seen[2].path.ends_with("/release"));
    assert_eq!(seen[2].json()["setup"], true);
}

#[test]
fn epoch_precedence_is_flag_environment_config_and_reports_keep_the_claim_epoch() {
    let op = Operator::new(false, FILES);
    for epoch in ["demo", "from-env", "from-flag"] {
        token(&op.tokens, epoch, "run", None);
    }
    let api = StandIn::start(|_, _| (200, demand(&[])));
    for (environment, flag, epoch) in [
        (None, None, "demo"),
        (Some("from-env"), None, "from-env"),
        (Some("from-env"), Some("from-flag"), "from-flag"),
    ] {
        let mut command = op.cmd(&api);
        if let Some(environment) = environment {
            command.env("CM_EPOCH", environment);
        }
        if let Some(flag) = flag {
            command.args(["--epoch", flag]);
        }
        let out = command.arg("demand").output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            api.other_requests().last().unwrap().path,
            format!("/v1/epochs/{epoch}/demand")
        );
    }

    let api = work_api(op.claim());
    let out = op
        .cmd(&api)
        .args([
            "claim",
            "--launch",
            "recorded",
            "--lane",
            "lane-a",
            "--card",
            "card-1",
            "--worktree",
        ])
        .arg(&op.work)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let out = op
        .cmd(&api)
        .env("CM_EPOCH", "from-env")
        .args([
            "ask",
            "--launch",
            "recorded",
            "--reason",
            "A decision is needed",
            "--worktree",
        ])
        .arg(&op.work)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        api.other_requests()[1].path,
        "/v1/epochs/demo/claims/claim-operator/asks"
    );
    let out = op
        .cmd(&api)
        .args([
            "--epoch",
            "from-flag",
            "ask",
            "--launch",
            "recorded",
            "--reason",
            "A decision is needed",
            "--worktree",
        ])
        .arg(&op.work)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(
        text(&out)
            .1
            .contains("the worktree's claim is in epoch demo")
    );
    assert_eq!(api.other_requests().len(), 2);
}

const MANUAL_ARGS: [&[&str]; 3] = [
    &[],
    &["--launch", "recorded"],
    &["--launch", "recorded", "--", "harness"],
];

#[test]
fn manual_clones_follow_the_claimed_repository() {
    for args in MANUAL_ARGS {
        let op = Operator::new(false, FILES);
        let other = repository(&op.path("other"), &[("src.txt", "other\n")]);
        let origin = op.path("other/origin.git");
        op.settings_prefix(&format!("[repositories]\n'O/R' = {origin:?}"));
        let tip = sh(&other, &["rev-parse", "HEAD"]);
        let mut claim = op.claim();
        claim["target"]["base"] = json!({"from": "preflight", "commit": tip});
        let api = work_api(claim);
        let out = op.work(&api).args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {:?}", text(&out));
        let seen = api.workflow();
        let request = &seen[seen.len() - 2];
        assert!(request.path.ends_with("/claims"));
        assert!(request.json().get("base").is_none());
        let work = op.clone_of(request);
        assert_eq!(
            sh(&work, &["remote", "get-url", "origin"]),
            origin.to_str().unwrap()
        );
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), tip);
        assert!(work.join(".cm/packet-seen").exists());
        assert_eq!(op.path("gauge-calls").exists(), !args.contains(&"--"));
    }
}

#[test]
fn a_queue_502_after_no_base_keeps_the_launch() {
    retry_base_read(QUEUE);
}

#[test]
fn a_card_502_after_no_base_keeps_the_launch() {
    retry_base_read(VIEW);
}

fn retry_base_read(path: &'static str) {
    let op = Operator::new(false, FILES);
    let view = op.card_files("o/r");
    let claim = op.claim();
    let lost = std::cell::Cell::new(false);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        read if read == path && !lost.replace(true) => (502, "bad gateway".to_owned()),
        QUEUE => (200, queue("lane-a", &["card-1"])),
        VIEW => (200, view.clone()),
        path if path.ends_with("/starts") => started(req),
        path if path.ends_with("/claims") => {
            if req.json().get("base").is_none() {
                (409, problem("no_base", "a work card needs a base"))
            } else {
                (200, claim.to_string())
            }
        }
        _ => (200, receipt("asked")),
    });
    let out = op
        .work(&api)
        .env("CM_PATIENCE_SECONDS", "5")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let mut seen = api.workflow();
    assert_eq!(seen.iter().filter(|req| req.path == path).count(), 2);
    seen.retain(|req| req.method != "GET");
    let [start, first, second, ask] = seen.as_slice() else {
        panic!("expected a start, two claims and an ask: {:?}", text(&out));
    };
    assert!(start.path.ends_with("/starts"));
    assert!(first.path.ends_with("/claims") && second.path == first.path);
    assert!(first.json().get("base").is_none());
    assert_eq!(second.json()["base"], op.base);
    assert_eq!(first.json()["launch"], start.json()["launch"]);
    assert_eq!(second.json()["launch"], start.json()["launch"]);
    assert!(ask.path.ends_with("/claim-operator/asks"));
    assert!(op.clone_of(start).join(".cm/packet-seen").exists());
}

#[test]
fn a_refused_card_read_after_no_base_stops_at_once() {
    let op = Operator::new(false, FILES);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        QUEUE => (200, queue("lane-a", &["card-1"])),
        VIEW => (404, problem("no_such_card", "the card is gone")),
        path if path.ends_with("/starts") => started(req),
        _ => (409, problem("no_base", "a work card needs a base")),
    });
    let out = op
        .work(&api)
        .env("CM_PATIENCE_SECONDS", "5")
        .output()
        .unwrap();
    let err = text(&out).1;
    assert!(
        !out.status.success() && err.contains("no_such_card: the card is gone"),
        "{err}"
    );
    let seen = api.workflow();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[2].path, QUEUE);
    assert_eq!(seen[3].path, VIEW);
}

#[test]
fn manual_base_retry_releases_a_mismatched_origin_without_running() {
    for args in MANUAL_ARGS {
        let op = Operator::new(false, FILES);
        op.settings_prefix(&format!(
            "[repositories]\n'o/r' = {:?}",
            op.path("other.git")
        ));
        op.github("o/old");
        // The card's file named another repository until the claim.
        let view = op.card_files("o/old");
        let claim = op.claim();
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                started(req)
            } else if req.path == VIEW {
                (200, view.clone())
            } else if req.path == QUEUE {
                (200, queue("lane-a", &["card-1"]))
            } else if req.path.ends_with("/claims") {
                if req.json().get("base").is_none() {
                    return (409, problem("no_base", "a work card needs a base"));
                }
                (200, claim.to_string())
            } else {
                (200, receipt("released"))
            }
        });
        let out = op
            .work(&api)
            .args(["--card", "card-1"])
            .args(args)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{args:?}: {:?}", text(&out));
        let mut seen = api.other_requests();
        seen.retain(|req| req.path != VIEW && req.path != QUEUE);
        let [first, second, release] = &seen[usize::from(args.is_empty())..] else {
            panic!("expected two claims and a release: {:?}", text(&out));
        };
        assert!(first.json().get("base").is_none());
        assert_eq!(second.json()["base"], op.base);
        assert_eq!(first.json()["launch"], second.json()["launch"]);
        assert!(release.path.ends_with("/release"));
        assert_eq!(release.json()["setup"], true);
        assert!(
            release.json()["reason"]
                .as_str()
                .unwrap()
                .contains("o/r maps to")
        );
        assert!(!op.clone_of(first).join(".cm/packet-seen").exists());
        if args.contains(&"--") {
            assert!(!op.path("gauge-calls").exists());
        } else {
            assert_eq!(
                std::fs::read_to_string(op.path("gauge-calls"))
                    .unwrap()
                    .lines()
                    .count(),
                1
            );
        }
    }
}

/// `card`'s view, with `role` and with `links` to the cards above it.
fn view_of(card: &str, role: Value, links: &[(&str, &str)]) -> Value {
    let mut view = json!({
        "detail":{"counters":{"asks":0,"attempts":0,"replaced":0,"rounds":0},
            "edits":0,"generation":1,"notes":[],"submissions":0,"role":role,
            "seat":{"band":"work","position":1},"standing":{"kind":"planned"}},
        "line":{"card":card,"lane":"lane-a","stale":[],"state":"planned","waits_on":[]},
        "history":[],"lineage":"l-1"
    });
    for (link, above) in links {
        view["line"][link] = json!(above);
    }
    view
}

#[test]
fn a_claim_takes_its_base_from_the_card_it_is_given_not_the_one_it_names() {
    // One naming card-1 is given the preflight of its child, which is in another repository.
    // A card ahead of it is under another card, and one under card-1 is held. One naming no
    // card is given the first the lane can hand out.
    for named in [true, false] {
        let op = Operator::new(false, FILES);
        let tools = repository(&op.path("tools"), &[("source", "tools\n")]);
        let tools = tools.with_file_name("origin.git");
        op.settings_prefix(&format!("[repositories]\n'o/tools' = {tools:?}"));
        let app = op.card_files("o/r");
        let cards = op.path("cards/work");
        let file = "+++\nrepo = 'o/tools'\n+++\n";
        let pin = commit(&cards, &[("demo/child.md", file)], "a child");
        let work = json!({"kind":"work","pin":1,"moves":0,"commits":[pin],"relies_on":[],
            "file":{"reference":format!("cmrn:demo:card/child@{pin}"),"hash":sha256(file)}});
        let preflight = json!({"kind":"preflight","pin":1});
        let views = [
            ("child", view_of("child", work, &[("parent", "card-1")])),
            (
                "child~pre~1",
                view_of("child~pre~1", preflight.clone(), &[("subject", "child")]),
            ),
            (
                "other~pre~1",
                view_of("other~pre~1", preflight, &[("subject", "other")]),
            ),
            (
                "other",
                view_of("other", json!({"kind":"bug","why":"ask"}), &[]),
            ),
        ];
        let mut belt: Value = serde_json::from_str(&queue(
            "lane-a",
            &["card-1~pre~1", "other~pre~1", "child~pre~1", "card-1"],
        ))
        .unwrap();
        belt["cards"][0]["claimable"] = json!(false);
        belt["cards"][0]["hold"] = json!({"kind":"full"});
        if !named {
            belt["cards"].as_array_mut().unwrap().remove(1);
        }
        let mut claim = reply("preflight", "claim-operator", &op.base, FAR);
        claim["card"] = json!("child~pre~1");
        claim["target"] = json!({"repository":"o/tools","branch":"card/demo/child"});
        tool(&op.path("bin"), "harness", ACCEPT);
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                return started(req);
            }
            if req.path == QUEUE {
                return (200, belt.to_string());
            }
            if req.path == VIEW {
                return (200, app.clone());
            }
            if let Some(card) = req.path.strip_prefix("/v1/epochs/demo/cards/") {
                let (_, view) = views.iter().find(|(name, _)| *name == card).unwrap();
                return (200, view.to_string());
            }
            if req.path.ends_with("/claims") {
                let Some(base) = req.json().get("base").cloned() else {
                    return (409, problem("no_base", "a preflight needs a base"));
                };
                let mut claim = claim.clone();
                claim["target"]["base"] = json!({"from":"client","commit":base});
                return (200, claim.to_string());
            }
            (200, receipt("judged"))
        });
        let mut command = op.work(&api);
        if named {
            command.args(["--card", "card-1"]);
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "{named}: {:?}", text(&out));
        let seen = api.other_requests();
        assert!(!seen.iter().any(|req| req.path.ends_with("/release")));
        let claims: Vec<_> = seen
            .iter()
            .filter(|req| req.path.ends_with("/claims"))
            .collect();
        assert_eq!(claims.len(), 2);
        assert_eq!(claims[1].json()["base"], sh(&tools, &["rev-parse", "main"]));
        for claim in claims {
            let card = claim.json().get("card").cloned();
            assert_eq!(card, named.then(|| json!("card-1")));
        }
    }
}

#[test]
fn a_commit_review_keeps_its_claim_across_a_card_502() {
    let op = Operator::new(false, FILES);
    tool(&op.path("bin"), "harness", ACCEPT);
    let claim = reply("review", "claim-operator", &op.base, FAR);
    let role = json!({"kind":"after","gate":"review","stage":1,"submission":1,"pin":1,
        "moves":0,"read":{"kind":"commit","commit":op.base}});
    let card = claim["card"].as_str().unwrap();
    let view = view_of(card, role, &[("subject", "card-1")]).to_string();
    let path = format!("/v1/epochs/demo/cards/{card}");
    let read = path.clone();
    let lost = std::cell::Cell::new(false);
    let api = api(claim, move |req, _| match req.path.as_str() {
        path if path == read && !lost.replace(true) => Some((502, "bad gateway".to_owned())),
        path if path == read => Some((200, view.clone())),
        path if path.ends_with("/starts") => Some(started(req)),
        path if path.ends_with("/result") => Some((200, receipt("judged"))),
        _ => None,
    });
    let out = op
        .work(&api)
        .env("CM_PATIENCE_SECONDS", "5")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.workflow();
    assert!(!seen.iter().any(|req| req.path.ends_with("/release")));
    let [start, claim, first, second, result] = seen.as_slice() else {
        panic!(
            "expected one claim, two reads and a verdict: {:?}",
            text(&out)
        );
    };
    assert!(claim.path.ends_with("/claims"));
    assert_eq!(claim.json()["launch"], start.json()["launch"]);
    assert_eq!(first.path, path);
    assert_eq!(second.path, first.path);
    assert!(result.path.ends_with("/claim-operator/result"));
    assert_eq!(result.json()["verdict"], "accept");
}

#[test]
fn a_replace_review_retried_by_hand_checks_its_clone_against_the_card_files_origin() {
    let op = Operator::new(false, FILES);
    op.settings_prefix(&format!(
        "[repositories]\n'o/r' = {:?}",
        op.path("origin.git")
    ));
    op.card_files("o/r");
    let cards = op.path("cards/work");
    let replaced = sh(&cards, &["rev-parse", "HEAD"]);
    let role = json!({"kind":"after","gate":"review","stage":1,"submission":1,"pin":1,"moves":0,
        "read":{"kind":"result","result":"replace","set":"0".repeat(64)}});
    let review = view_of("card-1", role, &[("subject", "bug")]).to_string();
    let mut claim = reply("review", "claim-operator", &replaced, FAR);
    claim["repeated"] = json!(true);
    claim["card"] = json!("card-1");
    claim["target"] = json!({"repository":"o/r","branch":"card/demo/card-1"});
    claim["judges"] = json!({"kind":"commit","commit":replaced});
    tool(&op.path("bin"), "harness", ACCEPT);
    let lost = std::cell::Cell::new(false);
    let lost_read = std::cell::Cell::new(false);
    let api = StandIn::start(move |req, _| match req.path.as_str() {
        VIEW if lost.get() && !lost_read.replace(true) => (502, "bad gateway".to_owned()),
        VIEW => (200, review.clone()),
        QUEUE => (200, queue("lane-a", &["card-1"])),
        path if path.ends_with("/starts") => started(req),
        path if path.ends_with("/claims") => {
            if req.json().get("base").is_none() {
                (409, problem("no_base", "a review needs a base"))
            } else if !lost.replace(true) {
                (503, problem("store", "lost the claim reply"))
            } else {
                (200, claim.to_string())
            }
        }
        path if path.ends_with("/release") => (200, receipt("released")),
        _ => (200, receipt("judged")),
    });
    let out = op
        .work(&api)
        .args(["--card", "card-1"])
        .env("CM_PATIENCE_SECONDS", "0")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let out = op.retry(&api, &retry_line(&out));
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.other_requests();
    assert!(!seen.iter().any(|req| req.path.ends_with("/release")));
    let clone = op.clone_of(&seen[0]);
    assert_eq!(
        sh(&clone, &["remote", "get-url", "origin"]),
        op.path("cards/origin.git").to_str().unwrap()
    );
    assert_eq!(sh(&clone, &["rev-parse", "HEAD"]), replaced);
}

#[test]
fn a_manual_claim_that_needs_a_base_is_refused_without_a_card_to_take_or_a_checkout() {
    for (empty, why) in [
        (
            true,
            "the queue of lane lane-a shows no claimable card under card-1",
        ),
        (false, "lanes.toml must be in a Git checkout"),
    ] {
        let op = Operator::new(false, FILES);
        op.settings_prefix("[repositories]");
        let view = op.card_files("o/r");
        if !empty {
            std::fs::remove_dir_all(op.path("cards/work/.git")).unwrap();
        }
        let api = StandIn::start(move |req, _| match req.path.as_str() {
            VIEW => (200, view.clone()),
            QUEUE if empty => (200, queue("lane-a", &[])),
            QUEUE => (200, queue("lane-a", &["card-1"])),
            path if path.ends_with("/starts") => started(req),
            _ => (409, problem("no_base", "a work card needs a base")),
        });
        let out = op.work(&api).args(["--card", "card-1"]).output().unwrap();
        let err = text(&out).1;
        assert!(!out.status.success() && err.contains(why), "{err}");
        let seen = api.other_requests();
        assert!(!op.clone_of(&seen[0]).exists());
        assert_eq!(seen.len(), 3 + usize::from(!empty));
    }
}

#[test]
fn manual_clone_validation_rejects_inline_credentials_before_git() {
    let op = Operator::new(false, FILES);
    let api = work_api(op.claim());
    tool(
        &op.path("bin"),
        "git",
        r#"touch "$HOME/git-called"; exit 1"#,
    );
    let path = op.path("config/cm/settings.toml");
    let settings = std::fs::read_to_string(&path).unwrap();
    let invalid = "https://userinfo@example.invalid/r";
    let mapped = format!("{settings}[repositories]\n'o/r' = '{invalid}'\n");
    let retired = format!("{settings}origin = '{invalid}'\n");
    for (config, error) in [
        (mapped, "inline credentials"),
        (retired, "Delete these lines: `origin` under [lanes.lane-a]"),
    ] {
        std::fs::write(&path, config).unwrap();
        for args in MANUAL_ARGS {
            let out = op.work(&api).args(args).output().unwrap();
            let err = text(&out).1;
            assert!(!out.status.success(), "{args:?}: {err}");
            assert!(!op.path("git-called").exists(), "{err}");
            assert!(!err.contains("userinfo"), "{err}");
            assert_eq!(err.matches(error).count(), 1, "{err}");
            assert!(!op.path("gauge-calls").exists());
            assert!(api.requests().is_empty());
        }
    }
}

/// A Git too old to push a pull-request card is refused before the build, not after it.
#[test]
fn manual_work_on_git_older_than_2_46_records_no_start_and_no_claim() {
    for (version, enough) in [("2.43.0", false), ("2.46.0", true)] {
        for args in MANUAL_ARGS {
            let op = Operator::new(false, FILES);
            let api = work_api(op.claim());
            tool(
                &op.path("bin"),
                "git",
                &format!(
                    r#"for last; do :; done
[ "$last" = --version ] && {{ echo 'git version {version}'; exit 0; }}
PATH="${{PATH#*:}}" exec git "$@""#
                ),
            );
            let out = op.work(&api).args(args).output().unwrap();
            let err = text(&out).1;
            assert_eq!(out.status.success(), enough, "{version} {args:?}: {err}");
            if enough {
                let seen = api.workflow();
                assert!(seen.last().unwrap().path.ends_with("/asks"), "{args:?}");
            } else {
                let refusal = "a pull-request card's push needs Git 2.46 or newer, and this is \"git version 2.43.0\"";
                assert!(err.contains(refusal), "{args:?}: {err}");
                assert!(api.requests().is_empty(), "{args:?}");
                assert!(!op.path(TREES).exists(), "{args:?}");
            }
        }
    }
}

#[test]
fn kitless_work_creates_an_unpinned_branch_at_fetched_main() {
    for lane in ["person", "script"] {
        for (repeated, missing) in [(false, true), (true, true), (true, false)] {
            let op = Operator::new(false, FILES);
            op.kitless(lane, false);
            let tip = commit(&op.work, &[("src.txt", "new\n")], "Advance main");
            sh(&op.work, &["checkout", "--detach", &op.base]);
            let mut claim = op.claim();
            claim.as_object_mut().unwrap().remove("packet");
            claim.as_object_mut().unwrap().remove("lease_until");
            claim["target"].as_object_mut().unwrap().remove("base");
            claim["repeated"] = json!(repeated);
            let api = work_api(claim);
            let dir = if missing {
                op.path("new")
            } else {
                op.work.clone()
            };
            let out = op
                .work(&api)
                .args(["--launch", "recorded", "--worktree"])
                .arg(&dir)
                .args(["--", "harness"])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{lane} {repeated} {missing}: {:?}",
                text(&out)
            );
            let seen = api.workflow();
            assert_eq!(seen[0].json().get("base").is_none(), missing);
            assert!(seen[1].path.ends_with("/asks"));
            assert_eq!(sh(&dir, &["branch", "--show-current"]), "card/demo/card-1");
            assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), tip);
            assert_eq!(std::fs::read(dir.join(".cm/packet-seen")).unwrap(), b"");
            assert!(!op.path("gauge-calls").exists());
        }
    }
}

#[test]
fn interrupted_manual_preflight_retries_at_the_mapped_tip() {
    use std::os::unix::process::ExitStatusExt;

    for explicit in [false, true] {
        let op = Operator::new(false, FILES);
        let other = repository(&op.path("other"), &[("src.txt", "other\n")]);
        let tip = sh(&other, &["rev-parse", "HEAD"]);
        op.settings_prefix(&format!(
            "[repositories]\n'o/r' = {:?}",
            op.path("other/origin.git")
        ));
        tool(
            &op.path("bin"),
            "harness",
            &format!("cat > .cm/packet-seen\n{ACCEPT}"),
        );
        tool(
            &op.path("bin"),
            "git",
            r#"
case "$CM_TEST_INTERRUPT:$*" in
    1:*"checkout --quiet --detach"*) kill -KILL "$PPID"; exit 1 ;;
esac
PATH="${PATH#*:}" exec git "$@"
"#,
        );
        let mut claim = op.claim();
        claim["card_kind"] = json!("preflight");
        claim["target"].as_object_mut().unwrap().remove("base");
        let api = StandIn::start(move |req, n| match n {
            0 => started(req),
            1 | 2 => {
                let mut claim = claim.clone();
                claim["repeated"] = json!(n == 2);
                (200, claim.to_string())
            }
            _ => (200, receipt("judged")),
        });
        let out = op
            .work(&api)
            .env("CM_TEST_INTERRUPT", "1")
            .output()
            .unwrap();
        assert_eq!(out.status.signal(), Some(libc::SIGKILL), "{:?}", text(&out));
        let seen = api.other_requests();
        assert_eq!(seen.len(), 2, "{:?}", text(&out));
        assert!(seen[1].json().get("base").is_none());
        let dir = op.clone_of(&seen[0]);
        assert_eq!(sh(&dir, &["config", "cm.pendingCheckout"]), "true");
        assert!(!dir.join(".cm/claim.json").exists());
        let mut retry = retry_line(&out);
        if explicit {
            retry.push_str(" -- harness");
        }
        let out = op.retry(&api, &retry);
        assert!(out.status.success(), "{:?}", text(&out));
        let seen = api.workflow();
        assert_eq!(seen.len(), 4, "{:?}", text(&out));
        assert_eq!(seen[1].json()["launch"], seen[2].json()["launch"]);
        assert_eq!(seen[2].json()["base"], tip);
        assert!(seen[3].path.ends_with("/result"));
        assert_eq!(seen[3].json()["target"], tip);
        assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), tip);
        assert!(dir.join(".cm/packet-seen").exists());
    }
}

#[test]
fn kitless_replay_uses_fetched_main_for_unpinned_direct_work() {
    for missing in [false, true] {
        let op = Operator::new(true, FILES);
        op.kitless("person", true);
        let tip = commit(&op.work, &[DIRECT_GRANT], "Grant direct work");
        sh(&op.work, &["checkout", "--detach", &op.base]);
        let mut claim = op.claim();
        claim.as_object_mut().unwrap().remove("lease_until");
        claim.as_object_mut().unwrap().remove("packet");
        claim["target"].as_object_mut().unwrap().remove("base");
        claim["repeated"] = json!(true);
        let dir = if missing {
            op.path("new")
        } else {
            op.work.clone()
        };
        let replay = |launch: &str, claim| {
            let api = work_api(claim);
            let out = op
                .work(&api)
                .args(["--launch", launch, "--worktree"])
                .arg(&dir)
                .args(["--", "harness"])
                .output()
                .unwrap();
            (out, api.workflow())
        };
        let (out, sent) = replay("recorded", claim.clone());
        assert!(out.status.success(), "{:?}", text(&out));
        assert!(sent[1].path.ends_with("/asks"));
        assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), tip);
        assert!(sh(&dir, &["branch", "--show-current"]).is_empty());
        assert_eq!(std::fs::read(dir.join(".cm/packet-seen")).unwrap(), b"");
        assert!(!op.path("gauge-calls").exists());

        if missing {
            std::fs::write(dir.join("src.txt"), "left by card-1\n").unwrap();
            claim["claim"] = json!("claim-2");
            claim["card"] = json!("card-2");
            claim["target"]["branch"] = json!("card/demo/card-2");
            tool(&op.path("bin"), "harness", "touch \"$HOME/started\"");
            let unchanged = unchanged_checkout(&dir);
            let (out, sent) = replay("next", claim);
            assert!(!out.status.success(), "{:?}", text(&out));
            let said = text(&out).1;
            assert!(
                said.contains(dir.to_str().unwrap()) && said.contains("src.txt"),
                "{said}"
            );
            assert_eq!(sent.len(), 2);
            assert!(sent[0].path.ends_with("/claims"));
            assert!(sent[1].path.ends_with("/claims/claim-2/release"));
            assert_eq!(sent[1].json()["setup"], true);
            assert!(!op.path("started").exists());
            unchanged();
        }
    }
}

#[test]
fn kitless_replay_uses_an_existing_pull_branch_without_a_base() {
    let op = Operator::new(false, FILES);
    op.kitless("script", false);
    let branch = "card/demo/card-1";
    sh(
        &op.work,
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
    );
    commit(&op.work, &[("src.txt", "new\n")], "Advance main");
    let mut claim = op.claim();
    claim.as_object_mut().unwrap().remove("packet");
    claim["target"].as_object_mut().unwrap().remove("base");
    claim["target"]["pull"] = json!(7);
    claim["repeated"] = json!(true);
    let api = work_api(claim);
    let out = op
        .work(&api)
        .args(["--launch", "recorded", "--", "harness"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let dir = op.path(&format!("{TREES}/recorded"));
    assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), op.base);
    assert_eq!(sh(&dir, &["branch", "--show-current"]), branch);
    assert!(dir.join(".cm/packet-seen").exists());
    assert!(!op.path("gauge-calls").exists());
}

#[test]
fn manual_direct_main_refresh_failure_is_a_setup_release() {
    failed_direct_fetch("refs/heads/main:");
}

#[test]
fn manual_direct_pin_fetch_failure_is_a_setup_release() {
    failed_direct_fetch("origin $PIN");
}

fn failed_direct_fetch(pattern: &str) {
    for missing in [false, true] {
        let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
        let flag = op.path("claimed");
        let claim = op.claim();
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                started(req)
            } else if req.path.ends_with("/claims") {
                std::fs::write(&flag, "").unwrap();
                (200, claim.to_string())
            } else {
                (200, receipt("released"))
            }
        });
        tool(
            &op.path("bin"),
            "git",
            &format!(
                r#"
if test -f "$HOME/claimed"; then
    case "$*" in *"fetch --quiet"*"{pattern}"*) echo "fetch failed" >&2; exit 1 ;; esac
fi
PATH="${{PATH#*:}}" exec git "$@"
"#
            ),
        );
        let dir = if missing {
            op.path("new")
        } else {
            op.work.clone()
        };
        let out = op
            .work(&api)
            .arg("--worktree")
            .arg(&dir)
            .env("PIN", &op.base)
            .output()
            .unwrap();
        assert!(!out.status.success(), "{:?}", text(&out));
        let seen = api.other_requests();
        assert_eq!(seen.len(), 3, "{:?}", text(&out));
        assert!(seen[2].path.ends_with("/release"));
        let body = seen[2].json();
        assert!(
            body["reason"].as_str().unwrap().contains("fetch failed"),
            "{body}"
        );
        assert_eq!(body["setup"], true, "{body}");
        assert!(!dir.join(".cm/packet-seen").exists());
    }
}

#[test]
fn manual_retry_cannot_use_a_pending_clone_for_a_different_repository() {
    for explicit in [false, true] {
        let op = Operator::new(false, FILES);
        op.settings_prefix(&format!(
            "[repositories]\n'o/r' = {:?}",
            op.path("other.git")
        ));
        op.github("o/old");
        let view = op.card_files("o/old");
        let mut claim = op.claim();
        claim["repeated"] = json!(true);
        let api = StandIn::start(move |req, n| match n {
            0 => started(req),
            1 => (409, problem("no_base", "a work card needs a base")),
            2 => (200, queue("lane-a", &["card-1"])),
            3 => (200, view.clone()),
            4 => (503, problem("store", "lost the claim reply")),
            5 => (200, claim.to_string()),
            _ => (200, receipt("released")),
        });
        let out = op
            .work(&api)
            .args(["--card", "card-1"])
            .env("CM_PATIENCE_SECONDS", "0")
            .output()
            .unwrap();
        assert!(!out.status.success(), "{:?}", text(&out));
        let mut retry = retry_line(&out);
        if explicit {
            retry.push_str(" -- harness");
        }
        let out = op.retry(&api, &retry);
        assert!(!out.status.success(), "{:?}", text(&out));
        let seen = api.other_requests();
        assert_eq!(seen.len(), 7, "{:?}", text(&out));
        assert_eq!(seen[4].json(), seen[5].json());
        assert!(seen[6].path.ends_with("/release"));
        assert_eq!(seen[6].json()["setup"], true);
        assert!(text(&out).1.contains("o/r maps to"));
        assert!(!op.clone_of(&seen[0]).join(".cm/packet-seen").exists());
    }
}

const PRICES: &str = r#"[prices]
"test-model" = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }"#;
const CODEX: &str = r#"{"type":"turn.completed","usage":{"input_tokens":1000000,"cached_input_tokens":600000,"cache_write_input_tokens":10000,"output_tokens":20000}}"#;
const CLAUDE: &str = r#"{"type":"result","total_cost_usd":0.8921,"usage":{"input_tokens":1,"cache_creation_input_tokens":5,"cache_read_input_tokens":3,"output_tokens":4}}"#;

#[test]
fn spend_totals_claude_cached_codex_and_unpriced_runs() {
    let history = tempfile::tempdir().unwrap();
    for (model, line, cost) in [
        ("first", CLAUDE, json!(0.8921)),
        ("second", CODEX, json!(1.27)),
        ("unpriced", CODEX, Value::Null),
    ] {
        let op = Operator::new(false, FILES);
        let claude = line == CLAUDE;
        if claude {
            let profile = op.claude();
            op.gauge("claude:testing", Some(&profile), &weekly(0, None));
        }
        let lanes = op.path("config/cm/lanes.toml");
        let table = std::fs::read_to_string(&lanes).unwrap();
        std::fs::write(lanes, table.replace("test-model", model)).unwrap();
        op.settings_prefix(&PRICES.replace("test-model", "second"));
        tool(
            &op.path("bin"),
            "harness",
            &format!("echo '{CLAUDE}'; printf '%s' '{line}'"),
        );
        let api = api(op.claim(), |req, _| {
            req.path
                .ends_with("/runs")
                .then(|| (503, problem("store", "down")))
        });
        let before = now();
        let out = op
            .work(&api)
            .env("XDG_STATE_HOME", history.path().join("state"))
            .args(["--launch", model, "--worktree"])
            .arg(&op.work)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let records = records(history.path());
        let record = records.last().unwrap();
        assert_eq!(record["epoch"], "demo");
        assert_eq!(record["lane"], "lane-a");
        assert_eq!(record["card"], "card-1");
        assert_eq!(record["launch"], model);
        let named = if claude { "claude-first" } else { model };
        assert_eq!(record["model"], named);
        assert_eq!(record["effort"], "low");
        assert_eq!(
            record["harness"],
            if claude { "claude-print" } else { "codex-exec" }
        );
        assert!((before..=now()).contains(&record["ended_at"].as_u64().unwrap()));
        assert_eq!(record.get("cost_usd"), Some(&cost), "{record}");
        let body = results(&api)[0].json();
        if claude {
            assert_eq!(
                record["usage"],
                json!({"input_tokens":1,"cached_input_tokens":3,"cache_write_input_tokens":5,"output_tokens":4})
            );
            assert_eq!(
                body["usage"],
                json!({"input_tokens":9,"cached_input_tokens":3,"output_tokens":4})
            );
        } else {
            assert_eq!(
                record["usage"],
                serde_json::from_str::<Value>(line).unwrap()["usage"]
            );
            assert_eq!(
                body["usage"],
                json!({"input_tokens":1000000,"cached_input_tokens":600000,"output_tokens":20000})
            );
        }
    }
    let spend = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_cm"))
            .env("XDG_STATE_HOME", history.path().join("state"))
            .env("HOME", history.path())
            .env("CM_TOKEN_DIR", history.path().join("tokens"))
            .env_remove("CM_API")
            .arg("spend")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        out
    };
    let report: Value = serde_json::from_slice(&spend(&["--json"]).stdout).unwrap();
    let row = |name: &str, cost: f64, runs: u64, unknown: u64| json!({"name":name, "runs":runs, "cost_usd":cost, "unknown":unknown});
    let total = 1.27 + 0.8921;
    assert_eq!(
        report["total"],
        json!({"cost_usd":total, "runs":3,"unknown":1})
    );
    assert_eq!(
        report["by_model"],
        json!([
            row("second", 1.27, 1, 0),
            row("claude-first", 0.8921, 1, 0),
            row("unpriced", 0., 1, 1)
        ])
    );
    assert_eq!(report["by_lane"], json!([row("lane-a", total, 3, 1)]));
    assert_eq!(report["by_card"], json!([row("demo/card-1", total, 3, 1)]));
    let plain = text(&spend(&[])).0;
    for part in [
        "Total  $2.16  3 runs  1 unknown",
        "By model",
        "second  $1.27",
        "claude-first  $0.89",
        "unpriced  $0.00  1 run  1 unknown",
        "By lane",
        "lane-a  $2.16",
        "By card",
        "demo/card-1  $2.16",
    ] {
        assert!(plain.contains(part), "{plain}");
    }
}

#[test]
fn a_claude_session_joins_lines_written_before_it_was_kept() {
    const SESSION: &str = "00000000-0000-4000-8000-000000000001";
    let op = Operator::new(false, FILES);
    let profile = op.claude();
    op.gauge("claude:testing", Some(&profile), &weekly(0, None));
    let history = op.tokens.join("state/cm/spend.jsonl");
    std::fs::create_dir_all(history.parent().unwrap()).unwrap();
    let old = r#"{"epoch":"demo","card":"card-1","lane":"lane-a","launch":"old","harness":"claude-print","model":"test-model","effort":"low","ended_at":42,"usage":{"input_tokens":1,"cached_input_tokens":3,"cache_write_input_tokens":5,"output_tokens":4},"cost_usd":0.5}"#;
    std::fs::write(&history, format!("{old}\n")).unwrap();
    let mut result: Value = serde_json::from_str(CLAUDE).unwrap();
    result["session_id"] = json!(SESSION);
    result["total_cost_usd"] = json!(0.25);
    tool(
        &op.path("bin"),
        "harness",
        &format!("echo '{result}'\n{ASK}"),
    );
    let api = api(op.claim(), |req, _| {
        req.path
            .ends_with("/runs")
            .then(|| (503, problem("store", "down")))
    });
    let out = op
        .work(&api)
        .args(["--launch", "new", "--worktree"])
        .arg(&op.work)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let [_, new]: [Value; 2] = records(&op.tokens).try_into().unwrap();
    assert_eq!(new["session_id"], SESSION);
    assert_eq!(new["cost_usd"], 0.25);
    let out = op
        .cmd(&api)
        .env("XDG_STATE_HOME", op.tokens.join("state"))
        // No token folder: the report is the file alone.
        .env("CM_TOKEN_DIR", op.path("no-tokens"))
        .args(["spend", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let report: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["total"],
        json!({"cost_usd": 0.75, "runs": 2, "unknown": 0})
    );
}

#[test]
fn spend_rejects_all_negative_and_nonfinite_rates_before_starting() {
    let op = Operator::new(false, FILES);
    op.settings_prefix(
        &PRICES
            .replace("input = 2", "input = -2")
            .replace("output = 8", "output = nan"),
    );
    let api = work_api(op.claim());
    let out = op.work(&api).output().unwrap();
    let why = text(&out).1;
    assert!(!out.status.success());
    for key in ["input", "output"] {
        assert!(why.contains(&format!("prices.test-model.{key}")), "{why}");
    }
    assert!(api.requests().is_empty());
}

#[test]
fn spend_never_borrows_the_kit_for_a_handwritten_command() {
    let op = Operator::new(false, FILES);
    op.settings_prefix(PRICES);
    let api = work_api(op.claim());
    let out = op
        .work(&api)
        .args(["--launch", "retry", "--worktree"])
        .arg(&op.work)
        .args(["--", "sh", "-c", &format!("echo '{CODEX}'")])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let [record]: [Value; 1] = records(&op.tokens).try_into().unwrap();
    assert_eq!(record["usage"]["input_tokens"], 1_000_000);
    assert_eq!(record["harness"], "sh");
    for field in ["model", "effort", "session_id", "cost_usd"] {
        assert_eq!(record.get(field), Some(&Value::Null), "{field}: {record}");
    }
}

/// A manual `cm work` that claims a check card gives it back before cloning its repository.
#[test]
fn manual_work_refuses_a_check_card_before_cloning() {
    for args in MANUAL_ARGS {
        let op = Operator::new(false, FILES);
        let other = repository(&op.path("other"), &[("src.txt", "other\n")]);
        let origin = op.path("other/origin.git");
        op.settings_prefix(&format!("[repositories]\n'O/R' = {origin:?}"));
        let tip = sh(&other, &["rev-parse", "HEAD"]);
        let mut claim = reply("check", "claim-operator", &tip, FAR);
        claim["target"]["base"] = json!({"from": "preflight", "commit": tip});
        let api = work_api(claim);
        let out = op.work(&api).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}: {:?}", text(&out));
        let seen = api.other_requests();
        let claimed = seen
            .iter()
            .find(|req| req.path.ends_with("/claims"))
            .unwrap();
        assert!(!op.clone_of(claimed).exists(), "{args:?}: cloned");
        let release = seen.last().unwrap();
        assert!(release.path.ends_with("/release"), "{}", release.path);
        let reason = release.json()["reason"].as_str().unwrap().to_owned();
        assert!(reason.contains("the ship script does"), "{reason}");
    }
}

#[test]
fn attempts_match_only_the_reported_thread_and_unambiguous_turn() {
    use sha2::{Digest, Sha256};

    for case in [
        "single",
        "missing",
        "wrong",
        "ambiguous",
        "selected",
        "resumed",
        "journal-only",
        "duplicate",
    ] {
        let op = Operator::new(false, FILES);
        let mut claim = op.claim();
        claim["generation"] = json!(7);
        claim["pins"]
            .as_array_mut()
            .unwrap()
            .push(json!({"reference":"rule/example@rev","hash":"ab"}));
        let api = work_api(claim.clone());
        tool(
            &op.path("bin"),
            "harness",
            r#"set -eu
cat > .cm/stdin
set -- "$XDG_STATE_HOME"/cm/attempts/*.start
test -f "$1"
cp "$1" .cm/before
echo '{"type":"thread.started","thread_id":"thread-owned"}'
dir=$CODEX_HOME/sessions/2026/03/05
mkdir -p "$dir"
file=$dir/rollout-date-thread-owned.jsonl
if test "$CASE" != missing; then
    id=thread-owned
    if test "$CASE" = wrong; then id=other; fi
    printf '{"type":"session_meta","payload":{"id":"%s","instructions":"PRIVATE_SENTINEL"}}\n' "$id" > "$file"
    if test "$CASE" = resumed; then
        echo '{"type":"turn_context","payload":{"turn_id":"old","model":"prior","effort":"low"}}' >> "$file"
    fi
    echo '{"type":"turn_context","payload":{"turn_id":"turn-2","model":"actual","effort":"high"}}' >> "$file"
    echo '{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":123456}}}}' >> "$file"
    if test "$CASE" = ambiguous || test "$CASE" = selected; then
        echo '{"type":"turn_context","payload":{"turn_id":"turn-3","model":"other","effort":"low"}}' >> "$file"
    fi
    if test "$CASE" = duplicate; then cp "$file" "$dir/rollout-other-thread-owned.jsonl"; fi
fi
echo '{"type":"session_meta","payload":{"id":"other"}}' > "$dir/rollout-date-other.jsonl"
if test "$CASE" = selected || test "$CASE" = resumed; then echo '{"type":"turn.started","turn_id":"turn-2"}'; fi
if test "$CASE" = resumed; then
    echo '{"type":"turn.completed","usage":{"input_tokens":123456,"cached_input_tokens":1000,"output_tokens":765}}'
elif test "$CASE" != journal-only; then
    echo '{"type":"turn.completed","usage":{"input_tokens":0,"cached_input_tokens":0,"output_tokens":0}}'
fi
echo '{"ask":"PRIVATE_SENTINEL"}' > .cm/result.json
"#,
        );
        let out = op
            .work(&api)
            .env("CODEX_HOME", op.path("journal"))
            .env("CASE", case)
            .output()
            .unwrap();
        assert!(out.status.success(), "{case}: {:?}", text(&out));
        let requests = api.workflow();
        let stored = api
            .requests()
            .into_iter()
            .find(|r| r.path.ends_with("/runs"))
            .unwrap()
            .json();
        let work = op.clone_of(&requests[0]);
        let start: Value =
            serde_json::from_slice(&std::fs::read(work.join(".cm/before")).unwrap()).unwrap();
        let stdin = std::fs::read(work.join(".cm/stdin")).unwrap();
        let rows = attempts(&op.tokens.join("state"));
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row["attempt"], start["attempt"]);
        assert_eq!(row["launch"], requests[0].json()["launch"]);
        assert_eq!(row["stage"], "worker");
        assert_eq!(row["generation"], 7);
        assert_eq!(row["pins"], claim["pins"]);
        assert_eq!(
            row["packet_sha256"],
            Sha256::digest(&stdin)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        assert_eq!(
            row["requested"],
            json!({"model":"test-model","effort":"low","harness":"codex-exec"})
        );
        assert_eq!(row["outcome"], json!({"exit":0}));
        let seen = &row["evidence"];
        assert_eq!(seen["thread_id"], "thread-owned");
        if matches!(case, "single" | "selected" | "resumed" | "journal-only") {
            assert_eq!(seen["turn_id"], "turn-2", "{case}: {row}");
            assert_eq!(seen["model"], "actual");
            assert_eq!(seen["effort"], "high");
        } else {
            for key in ["turn_id", "model", "effort"] {
                assert!(seen[key].is_null(), "{case}: {row}");
            }
        }
        let spend = records(&op.tokens);
        assert_eq!(spend.len(), 1);
        assert_eq!(spend[0]["session_id"], "thread-owned");
        assert_eq!(stored["session"], "thread-owned");
        assert_eq!(stored["id"], row["attempt"]);
        let calls = matches!(case, "single" | "journal-only").then_some(1);
        assert_eq!(stored["shape"]["model_calls"].as_u64(), calls, "{case}");
        assert_eq!(stored["pins"], row["pins"]);
        assert_eq!(stored["packet_hash"], row["packet_sha256"]);
        assert!(requests[2].path.ends_with("/asks"));
        if matches!(case, "resumed" | "ambiguous" | "journal-only") {
            assert!(seen["usage"].is_null(), "{case}: {seen}");
        } else {
            assert_eq!(seen["usage"]["input_tokens"], 0);
            assert_eq!(seen["usage"]["output_tokens"], 0);
            assert!(seen["usage"]["cache_write_input_tokens"].is_null());
        }
        if case == "resumed" {
            assert_eq!(requests[2].json()["usage"]["input_tokens"], 123456);
            assert_eq!(spend[0]["usage"]["input_tokens"], 123456);
        } else if case == "journal-only" {
            assert!(requests[2].json()["usage"].is_null());
        } else {
            assert_eq!(
                requests[2].json()["usage"],
                json!({"input_tokens":0,"cached_input_tokens":0,"output_tokens":0})
            );
        }
    }
}

#[test]
fn attempts_preserve_mixed_claude_keys_and_one_meter() {
    let op = Operator::new(false, FILES);
    let profile = op.claude();
    op.gauge("claude:testing", Some(&profile), &weekly(0, None));
    token(&op.tokens, "demo", "read", None);
    let api = work_api(op.claim());
    let event = json!({"type":"result","result":"PRIVATE_SENTINEL","session_id":"session-1",
        "usage":{"input_tokens":3,"output_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":5},
        "modelUsage":{"model-a":{"inputTokens":3,"costUSD":0.2,"canonicalModel":"PRIVATE_SENTINEL"},
                      "provider/model-b[1m]@20260101":{"outputTokens":0,"cacheReadInputTokens":5,"costUSD":0.1}},
        "total_cost_usd":0.3});
    tool(
        &op.path("bin"),
        "harness",
        &format!("echo '{event}'\necho '{event}'"),
    );
    let out = op.work(&api).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let state = op.tokens.join("state");
    let rows = attempts(&state);
    assert_eq!(rows.len(), 1);
    let seen = &rows[0]["evidence"];
    assert!(seen["model"].is_null() && seen["effort"].is_null());
    assert_eq!(seen["model_usage"].as_object().unwrap().len(), 2);
    assert_eq!(seen["model_usage"]["model-a"]["input_tokens"], 3);
    assert!(seen["model_usage"]["model-a"]["output_tokens"].is_null());
    assert_eq!(
        seen["model_usage"]["provider/model-b[1m]@20260101"]["output_tokens"],
        0
    );
    assert_eq!(seen["usage"]["input_tokens"], 3);
    assert_eq!(seen["usage"]["cached_input_tokens"], 5);
    assert_eq!(seen["total_cost_usd"], 0.3);
    let stored = api.other_requests()[2].json();
    assert_eq!(stored["id"], rows[0]["attempt"]);
    assert_eq!(stored["record"], event);
    // The fixture keeps its state folder among the token folders, where it'd pass for an epoch.
    let tokens = op.path("read-tokens");
    token(&tokens, "demo", "read", None);
    let out = op
        .cmd(&api)
        .env("CM_TOKEN_DIR", &tokens)
        .args(["spend", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let spend: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(spend["total"], json!({"runs":1,"cost_usd":0.3,"unknown":0}));
    assert_eq!(api.workflow()[2].json()["usage"]["input_tokens"], 8);
}

#[test]
fn five_hour_hold_precedes_both_manual_starts_and_direct_claims() {
    let detail = "codex 5-hour gauge: 100%";
    let op = Operator::new(false, FILES);
    let api = work_api(op.claim());
    op.gauge("codex", None, common::FULL_FIVE_HOUR);
    for direct in [false, true] {
        let mut cmd = op.work(&api);
        cmd.arg("--worktree").arg(&op.work);
        if direct {
            cmd.args(["--launch", "recorded", "--", "codex", "-"]);
        }
        let out = cmd.output().unwrap();
        let err = text(&out).1;
        assert!(!out.status.success() && err.contains(detail), "{err}");
        assert!(!err.contains("weekly gauge"), "{err}");
        assert!(api.other_requests().is_empty());
    }
}

#[test]
fn a_manual_start_takes_the_second_listed_account_while_the_first_is_held() {
    let op = Operator::new(false, FILES);
    let first = op.claude();
    let second = op.path(".claude-second");
    std::fs::create_dir(&second).unwrap();
    let path = op.path("config/cm/settings.toml");
    tool(
        &op.path("bin"),
        "codexbar",
        r#"
printf '%s\n' "${CLAUDE_CONFIG_DIR##*/}" >> "$HOME/gauge-calls"
cat "$HOME/used${CLAUDE_CONFIG_DIR##*/}"
"#,
    );
    tool(
        &op.path("bin"),
        "harness",
        &format!("printf '%s' \"$CLAUDE_CONFIG_DIR\" > \"$HOME/ran\"\n{ASK}"),
    );
    let used = |profile: &str, five_hour: u32, weekly: u32| {
        let reading = json!([{"usage": {
            "primary": {"windowMinutes": 300, "usedPercent": five_hour},
            "secondary": {"usedPercent": weekly}
        }}]);
        std::fs::write(
            op.path(&format!("used.claude-{profile}")),
            reading.to_string(),
        )
        .unwrap();
    };
    // A held first account, then one with room again, for a new launch and a recorded one.
    for (weekly, expected) in [(90, &second), (89, &first)] {
        used("testing", 0, weekly);
        used("second", 0, 0);
        for recorded in [false, true] {
            let _ = std::fs::remove_file(op.path("gauge-calls"));
            let api = work_api(op.claim());
            let otlp = common::telemetry::collector();
            let mut cm = op.work(&api);
            cm.env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
                .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json");
            cm.arg("--settings").arg(&path);
            if recorded {
                cm.args(["--launch", &format!("recorded-{weekly}")]);
            }
            let out = cm.output().unwrap();
            assert!(out.status.success(), "{:?}", text(&out));
            let ran = std::fs::read_to_string(op.path("ran")).unwrap();
            assert_eq!(ran, expected.to_str().unwrap());
            let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
            assert_eq!(calls.lines().count(), 2);
            assert_eq!(api.admissions().len(), 1);
            use common::telemetry::{attribute, named, spans};
            let all = spans(&otlp, "/v1/traces", "Human decision needed");
            let account = expected.file_name().unwrap().to_str().unwrap();
            let account = account.replace(".claude-", "claude:");
            for name in ["cm.start", "cm.claim", "cm.worker"] {
                if recorded && name == "cm.start" {
                    continue;
                }
                let span = named(&all, name);
                assert_eq!(
                    attribute(span, "cm.account")["stringValue"],
                    account,
                    "{name}"
                );
            }
        }
    }
    used("testing", 0, 95);
    used("second", 100, 0);
    let api = work_api(op.claim());
    let out = op.work(&api).arg("--settings").arg(&path).output().unwrap();
    let err = text(&out).1;
    assert!(!out.status.success(), "{err}");
    for said in [
        "claude:testing weekly gauge: 95% weekly",
        "claude:second 5-hour gauge: 100% 5-hour",
    ] {
        assert!(err.contains(said), "{said}: {err}");
    }
    assert!(api.other_requests().is_empty());
}

/// The lane's first engine is Codex, and it lists a Claude one after it.
fn two_engines() -> Operator {
    let op = Operator::new(false, FILES);
    token(&op.tokens, "demo", "read", None);
    std::fs::create_dir(op.path(".claude-testing")).unwrap();
    let lanes = op.path("config/cm/lanes.toml");
    let table = std::fs::read_to_string(&lanes).unwrap();
    let also = r#"effort = "low", also = [{ harness = "claude-print", model = "claude-second", effort = "high" }], "#;
    std::fs::write(lanes, table.replace(r#"effort = "low", "#, also)).unwrap();
    let settings = op.path("config/cm/settings.toml");
    let text = std::fs::read_to_string(&settings).unwrap().replace(
        "[harnesses]\n",
        "[harnesses]\nclaude-print = ['harness', '{model}', '{effort}']\n",
    );
    std::fs::write(settings, text).unwrap();
    tool(
        &op.path("bin"),
        "codexbar",
        r#"printf '[{"usage":{"secondary":{"usedPercent":0}}}]\n'"#,
    );
    tool(
        &op.path("bin"),
        "harness",
        &format!("printf '%s' \"$* ${{CLAUDE_CONFIG_DIR##*/}}\" > \"$HOME/ran\"\n{ASK}"),
    );
    op
}

/// The API's side of `card-1`, a work card that names the lane's second engine.
fn names_the_second(op: &Operator) -> StandIn {
    card_1(op, true)
}

fn card_1(op: &Operator, names_the_second: bool) -> StandIn {
    let mut claim = op.claim();
    let mut view = json!({
        "detail": {
            "counters": {"asks": 0, "attempts": 0, "replaced": 0, "rounds": 0},
            "edits": 0, "generation": 0, "notes": [], "submissions": 0,
            "role": {"kind": "work", "file": {"reference": "cmrn:demo:card/card-1@0", "hash": "00"},
                "pin": 1, "moves": 0, "commits": [], "relies_on": []},
            "seat": {"band": "gate", "position": 1},
            "standing": {"kind": "planned"}
        },
        "line": {"card": "card-1", "lane": "lane-a", "stale": [], "state": "planned", "waits_on": []},
        "history": [], "lineage": "l-1"
    });
    if names_the_second {
        claim["engine"] =
            json!({"harness": "claude-print", "model": "claude-second", "effort": "high"});
        view["detail"]["role"]["model"] = json!("claude-second");
    }
    api(claim, move |req, _| {
        if req.path.ends_with("/cards/card-1") {
            return Some((200, view.to_string()));
        }
        req.path.ends_with("/starts").then(|| started(req))
    })
}

#[test]
fn a_named_manual_card_runs_on_the_engine_it_names() {
    let op = two_engines();
    let api = names_the_second(&op);
    let out = op.work(&api).args(["--card", "card-1"]).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let ran = std::fs::read_to_string(op.path("ran")).unwrap();
    assert_eq!(ran, "claude-second high .claude-testing");
    let row = records(&op.tokens).pop().unwrap();
    assert_eq!(
        (&row["harness"], &row["model"], &row["effort"]),
        (
            &json!("claude-print"),
            &json!("claude-second"),
            &json!("high")
        )
    );
}

#[test]
fn an_unnamed_manual_claim_for_another_engine_goes_back_and_a_given_command_runs() {
    let op = two_engines();
    let api = names_the_second(&op);
    let out = op.work(&api).output().unwrap();
    let err = text(&out).1;
    assert!(!out.status.success(), "{err}");
    assert!(!op.path("ran").exists(), "{err}");
    let seen = api.other_requests();
    let claim = seen.iter().find(|r| r.path.ends_with("/claims")).unwrap();
    assert!(!op.clone_of(claim).exists(), "the new clone is left: {err}");
    let release = seen.last().unwrap();
    assert!(release.path.ends_with("/release"), "{}", release.path);
    assert_eq!(release.json()["setup"], true);
    assert_eq!(
        release.json()["reason"],
        "card-1 is to run on claude-print claude-second at high, and this agent was started on \
         codex-exec test-model at low. It ran nothing. To start card-1 on its own engine, give \
         --card card-1"
    );

    let out = op
        .work(&api)
        .args(["--launch", "recorded", "--", "harness", "by-hand"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let ran = std::fs::read_to_string(op.path("ran")).unwrap();
    assert!(ran.starts_with("by-hand"), "{ran}");
}

/// Whichever engine the card runs on, as the loop has it.
#[test]
fn a_manual_worker_starts_nothing_on_a_lane_with_an_engine_that_cannot_start() {
    let claude = "claude-print = ['harness', '{model}', '{effort}']\n";
    let codex = "codex-exec = [\"harness\"]\n";
    let card: &[&str] = &["--card", "card-1"];
    for (removed, names_the_second, args, said) in [
        (
            claude,
            false,
            card,
            "harness claude-print has no command in settings",
        ),
        (
            codex,
            true,
            card,
            "harness codex-exec has no command in settings",
        ),
    ] {
        let op = two_engines();
        let settings = op.path("config/cm/settings.toml");
        let text_of = std::fs::read_to_string(&settings).unwrap();
        assert!(text_of.contains(removed), "{text_of}");
        std::fs::write(&settings, text_of.replace(removed, "")).unwrap();
        let api = card_1(&op, names_the_second);
        let out = op.work(&api).args(args).output().unwrap();
        let err = text(&out).1;
        assert!(!out.status.success(), "{err}");
        assert!(err.contains(said), "{err}");
        assert!(!op.path("ran").exists(), "{err}");
        let sent = api.other_requests();
        assert!(sent.iter().all(|req| req.method == "GET"), "{err}");

        // A command given by hand needs none of them.
        let out = op
            .work(&api)
            .args(["--launch", "recorded", "--", "harness", "by-hand"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert!(op.path("ran").exists());
    }
}

#[test]
fn both_harnesses_and_a_retry_after_a_refusal_read_the_same_change() {
    for claude in [false, true] {
        let op = Operator::new(false, FILES);
        if claude {
            let profile = op.claude();
            op.gauge("claude:testing", Some(&profile), &weekly(0, None));
        }
        let head = change::branch(&op.work, &op.base, &[("src.txt", "b\n")]);
        let refuse = if claude { "" } else { REFUSAL };
        let command = if claude {
            CLAUDE_COMMAND
        } else {
            CODEX_COMMAND
        };
        tool(
            &op.path("bin"),
            "harness",
            &format!(
                r#"cat >> "$HOME/seen"
echo run >> "$HOME/runs"
if [ -n '{refuse}' ] && [ "$(grep -c . "$HOME/runs")" = 1 ]; then echo '{refuse}'; exit 1; fi
{command}
printf '{{"verdict":"accept","findings":[],"blocked":null}}' > .cm/result.json"#
            ),
        );
        let claim = reply("review", "claim-operator", &op.base, FAR);
        let api = api(change::judging(claim, &head), |req, _| {
            if req.path.ends_with("/starts") {
                return Some(started(req));
            }
            req.path
                .ends_with("/result")
                .then(|| (200, receipt("judged")))
        });
        let out = op.work(&api).output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let seen = std::fs::read_to_string(op.path("seen")).unwrap();
        let runs = if claude { 1 } else { 2 };
        let one = &seen[..seen.len() / runs];
        assert!(one.contains("diff --git a/src.txt b/src.txt"), "{seen}");
        assert_eq!(seen, one.repeat(runs));
        assert_eq!(attempts(&op.tokens.join("state")).len(), runs);
    }
}

/// What `cm capture` sends for a command is what `cm work` sends for a worker that ran it, but
/// for the claim: the counts, cost, session and harness JSON are equal.
#[test]
fn a_captured_codex_run_counts_as_the_same_worker_does() {
    let op = Operator::new(false, FILES);
    op.settings(r#"["codex", "exec", "--json", "-"]"#);
    op.settings_prefix(
        "[prices]\nactual = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }\n\
         test-model = { input = 2, cached_input = 0.5, cache_write = 3, output = 8 }",
    );
    tool(
        &op.path("bin"),
        "codex",
        r#"cat > "$HOME/stdin"
pwd -P > "$HOME/ran-in"
if [ -d .cm ]; then printf '{"ask":"done"}\n' > .cm/result.json; fi
mkdir -p "$CODEX_HOME/sessions/2026/03/05"
printf '%s\n' '{"type":"session_meta","payload":{"id":"thread-1"}}' '{"type":"turn_context","payload":{"turn_id":"t","model":"actual","effort":"high"}}' > "$CODEX_HOME/sessions/2026/03/05/rollout-date-thread-1.jsonl"
echo '{"type":"thread.started","thread_id":"thread-1"}'
echo '{"type":"turn.completed","usage":{"input_tokens":1000000,"cached_input_tokens":400000,"cache_write_input_tokens":100000,"output_tokens":50000}}'
"#,
    );
    token(&op.tokens, "demo", "admin", None);
    let api = work_api(op.claim());
    let codex_home = op.path("journal");
    let out = (op.work(&api).env("CODEX_HOME", &codex_home).output()).unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let folder = op.path("elsewhere");
    std::fs::create_dir(&folder).unwrap();
    let out = op
        .cmd(&api)
        .env("CODEX_HOME", &codex_home)
        .current_dir(&folder)
        .args(["capture", "--stage", "second-opinion", "--card", "topic"])
        .args(["--settings", "../config/cm/settings.toml", "--"])
        .args(["codex", "exec", "--json", "-"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(text(&out).1, "");
    let ran_in = std::fs::read_to_string(op.path("ran-in")).unwrap();
    assert_eq!(
        Path::new(ran_in.trim()),
        folder.canonicalize().unwrap(),
        "the command ran elsewhere"
    );
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    let runs: Vec<_> = (api.other_requests().into_iter())
        .filter(|req| req.path.ends_with("/runs"))
        .collect();
    let [worker, captured] = &runs[..] else {
        panic!("{runs:?}");
    };
    let (worker, captured) = (worker.json(), captured.json());
    for field in [
        "input_tokens",
        "cached_input_tokens",
        "cache_write_input_tokens",
        "output_tokens",
        "cost_usd",
        "session",
        "record",
        "harness",
        "client_version",
    ] {
        assert!(!worker[field].is_null(), "{field}");
        assert_eq!(captured[field], worker[field], "{field}");
    }
    assert_eq!(captured["cost_usd"], 1.9);
    // The worker's are its kit's. A captured run has the ones the journal names.
    assert_eq!(worker["model"], "test-model");
    assert_eq!(captured["model"], "actual");
    assert_eq!(captured["effort"], "high");
    assert_eq!(captured["stage"], "second-opinion");
    assert_eq!(captured["card"], "topic");
    for field in ["launch", "generation", "packet_hash", "pins"] {
        assert!(captured[field].is_null(), "{field}");
    }
    // The same shape, but for the packet it was not given.
    let shape = |run: &Value| {
        let mut shape = run["shape"].as_object().unwrap().clone();
        assert!(shape.remove("wall_ms").unwrap().is_u64());
        let bytes = ["packet_bytes", "added_bytes"].map(|key| shape.remove(key));
        (shape, bytes)
    };
    let (of_worker, of_captured) = (shape(&worker), shape(&captured));
    assert_eq!(of_worker.1, [Some(json!(13)), Some(json!(0))]);
    assert_eq!(of_captured.1, [None, None]);
    assert_eq!(of_captured.0, of_worker.0);
    assert_eq!(attempts(&op.tokens.join("state")).len(), 1);
}

#[test]
fn signed_out_holds_configured_and_direct_work_before_claim() {
    let op = Operator::new(false, FILES);
    let profile = op.claude();
    op.gauge("claude:testing", Some(&profile), "exit 1");
    tool(
        &op.path("bin"),
        "claude",
        r#"
test "$*" = "auth status" || exit 2
echo '{"loggedIn":false}'
"#,
    );
    let api = work_api(op.claim());
    for direct in [true, false] {
        let mut cmd = op.work(&api);
        cmd.arg("--worktree").arg(&op.work);
        if direct {
            cmd.env("CLAUDE_CONFIG_DIR", &profile)
                .args(["--launch", "recorded", "--", "claude", "-p"]);
        }
        let out = cmd.output().unwrap();
        let err = text(&out).1;
        assert!(
            !out.status.success()
                && err.contains("claude:testing signed out")
                && err.contains("CLAUDE_CONFIG_DIR=~/.claude-testing claude auth login"),
            "{err}"
        );
        assert!(api.other_requests().is_empty());
    }
}

/// Reduced from the December 26 event sequence. The host failed before the turn began.
#[test]
fn a_host_that_never_started_cannot_approve_a_review() {
    let op = Operator::new(false, FILES);
    op.settings(r#"["codex", "exec", "-"]"#);
    std::fs::write(op.path("events"), include_str!("host-start.jsonl")).unwrap();
    tool(
        &op.path("bin"),
        "codex",
        r#"
case " $* " in *" --json "*) ;; *) exit 2 ;; esac
cat >/dev/null
cat "$HOME/events"
printf '{"verdict":"accept","findings":[],"blocked":null}' > .cm/result.json
"#,
    );
    let claim = reply("review", "claim-operator", &op.base, FAR);
    let head = change::branch(&op.work, &op.base, &[("src.txt", "b\n")]);
    let api = api(change::judging(claim, &head), |req, _| {
        if req.path.ends_with("/starts") {
            return Some(started(req));
        }
        req.path
            .ends_with("/result")
            .then(|| (200, receipt("judged")))
    });
    let out = op
        .work(&api)
        .args(["--until-dry", "--cards", "1"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let sent: Vec<_> = results(&api)
        .into_iter()
        .filter(|req| !req.path.ends_with("/starts"))
        .collect();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].path.ends_with("/release"), "{:?}", text(&out));
    let body = sent[0].json();
    assert_eq!(body["setup"], true);
    assert_eq!(body["usage"]["output_tokens"], 2, "{body}");
    assert_eq!(
        body["reason"],
        "the reader could not check the subject: codex-exec: no command ran: code-mode host failed to start"
    );
    assert!(text(&out).0.contains("given back"));
}

#[test]
fn claude_preflight_needs_a_bash_result_and_counts_a_missing_file() {
    for ran in [false, true] {
        let op = Operator::new(false, FILES);
        op.settings(r#"["harness", "-p", "--output-format=json", "--", "prompt"]"#);
        let profile = op.claude();
        op.gauge("claude:testing", Some(&profile), &weekly(0, None));
        let calls = include_str!("../run_loop/claude/two-calls.jsonl");
        let mut lines = calls.lines().skip(4);
        let call = lines.next().unwrap();
        let result = if ran {
            lines.next().unwrap()
        } else {
            r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_2","is_error":true,"content":"spawn failed: 'check --token private-marker'"}]}}"#
        };
        std::fs::write(op.path("events"), format!("{call}\n{result}\n")).unwrap();
        tool(
            &op.path("bin"),
            "harness",
            r#"
cat >/dev/null
echo "$*" > "$HOME/args"
cat "$HOME/events"
echo '{"type":"result","is_error":false}'
printf '{"verdict":"fix","findings":[{"row":"new","text":"missing file"}],"blocked":null}' > .cm/result.json
"#,
        );
        let claim = reply("preflight", "claim-operator", &op.base, FAR);
        let api = api(claim, |req, _| {
            if req.path.ends_with("/starts") {
                return Some(started(req));
            }
            req.path
                .ends_with("/result")
                .then(|| (200, receipt("judged")))
        });
        let out = op.work(&api).output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let sent: Vec<_> = results(&api)
            .into_iter()
            .filter(|req| !req.path.ends_with("/starts"))
            .collect();
        assert_eq!(sent.len(), 1);
        let body = sent[0].json();
        if ran {
            assert_eq!(body["verdict"], "fix", "{body}");
        } else {
            assert!(sent[0].path.ends_with("/release"), "{body}");
            assert_eq!(body["setup"], true);
            assert_eq!(
                body["reason"],
                "the reader could not check the subject: claude-print: no command ran: command failed to start"
            );
        }
        assert_eq!(
            std::fs::read_to_string(op.path("args")).unwrap().trim(),
            "-p --output-format stream-json --verbose -- prompt"
        );
    }
}

#[test]
fn late_worker_refusal_stops_the_first_start_or_recorded_claim() {
    for args in [&[][..], &["--launch", "recorded"]] {
        let op = Operator::new(false, FILES);
        let api = work_api(op.claim());
        quota::refuse_during_admit(
            &api,
            &op.tokens.join("state/cm/demo"),
            &op.path("config/cm/settings.toml"),
            "Retry",
        );
        let out = op.work(&api).args(args).output().unwrap();
        let err = text(&out).1;
        assert!(
            err.contains("codex refused during setup"),
            "{args:?}: {err}"
        );
        assert!(!out.status.success());
        assert_eq!(api.admissions().len(), 1);
        assert!(api.other_requests().is_empty());
    }
}

#[test]
fn codex_can_return_the_wait_from_the_work_help_without_a_patch() {
    let op = Operator::new(false, FILES);
    forge(op.dir.path(), OPENS_ONE);
    let help = cm_command().args(["work", "--help"]).output().unwrap();
    let help = text(&help).0;
    let example = help.lines().find(|line| line.starts_with('{')).unwrap();
    let (work, report, runs) =
        codex_runs(&op, &format!("printf '%s' '{example}' > \"$3\"; exit 0"));
    assert_eq!(runs, 1);
    let schema: Value =
        serde_json::from_slice(&std::fs::read(work.join(".cm/result.schema.json")).unwrap())
            .unwrap();
    let description = schema["properties"]["until"]["description"]
        .as_str()
        .unwrap();
    assert!(description.contains("wait for a fact. Ask for a decision"));
    assert!(description.contains("Each later wait spends an attempt"));
    assert!(help.contains(description));
    assert!(report.path.ends_with("/release"));
    assert_eq!(
        report.json(),
        json!({"until":{"live":"app","version":"1.2.3"},"note":"Run the smoke test once the app is live."})
    );
}
