//! Operator shortcuts through the same API and worktree setup as a launched worker.

use super::*;

const ASK: &str = r#"#!/bin/sh
set -eu
cat > .cm/packet-seen
printf '{"ask":"Human decision needed"}\n' > .cm/result.json
"#;

struct Operator {
    dir: tempfile::TempDir,
    work: PathBuf,
    tokens: PathBuf,
    base: String,
}

impl Operator {
    fn new(adopts: bool, files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (work, tokens, base) = scene(dir.path(), "lane-a", files);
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
        tool(&fixture.path("bin"), "harness", ASK);
        std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cm"), fixture.path("bin/cm")).unwrap();
        fixture.gauge(
            "codex",
            None,
            r#"printf '[{"usage":{"secondary":{"usedPercent":0}}}]\n'"#,
        );
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn settings(&self, command: &str) {
        std::fs::write(
            self.path("config/cm/settings.toml"),
            format!(
                "[harnesses]\ncodex-exec = {command}\n\
                 [lanes.lane-a]\norigin = {:?}\nworktrees = 'clones'\n",
                self.path("origin.git"),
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

    fn claude(&self) -> PathBuf {
        let profile = self.path(".claude-testing");
        std::fs::create_dir(&profile).unwrap();
        for file in ["lanes.toml", "settings.toml"] {
            let path = self.path(&format!("config/cm/{file}"));
            let mut text = std::fs::read_to_string(&path)
                .unwrap()
                .replace("codex-exec", "claude-print");
            if file == "settings.toml" {
                text.push_str("profile = 'testing'\n");
            }
            std::fs::write(path, text).unwrap();
        }
        profile
    }

    fn gauge(&self, account: &str, profile: Option<&Path>, read: &str) {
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
        let mut cmd = Command::new(program);
        cmd.current_dir(self.dir.path())
            .env("HOME", self.dir.path())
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

    fn work(&self, api: &StandIn) -> Command {
        let mut cmd = self.cmd(api);
        cmd.args(["work", "--lane", "lane-a"]);
        cmd
    }

    fn claim(&self) -> Value {
        reply("work", "claim-operator", &self.base, FAR)
    }

    fn clone_of(&self, start: &Request) -> PathBuf {
        self.path("clones")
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

fn work_api(claim: Value) -> StandIn {
    api(claim, |req, _| {
        req.path.ends_with("/starts").then(|| started(req))
    })
}

fn demand(cards: &[&str]) -> String {
    json!({"lanes": [{"lane": "lane-a", "claimable": cards, "starts_pending": 0,
        "starts_unclaimed": 0, "capacity_left": 1}]})
    .to_string()
}

fn weekly(used: u64, reset: Option<&str>) -> String {
    let reading = json!([{"usage": {"secondary": {"usedPercent": used, "resetsAt": reset}}}]);
    format!("printf '%s\\n' '{reading}'")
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
                assert!(err.contains(&format!("{account} held")), "{err}");
                assert!(err.contains(&why), "{err}");
                assert!(api.requests().is_empty());
                assert!(!op.work.join(".cm").exists());
            }
        }
        let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
        assert_eq!(calls.lines().count(), 4, "{calls}");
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
                for path in ["gauge-calls", "clones", "ran"] {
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
    op.settings_prefix(&format!(
        "push_through = [{{ account = 'codex', until = '{reset}' }}]"
    ));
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
    let out = op
        .work(&api)
        .env("CM_PATIENCE_SECONDS", "12")
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}\n{stderr}");
    assert!(stderr.contains("codex pushed through"), "{stderr}");
    let seen = api.requests();
    assert_eq!(seen.len(), 4);
    assert!(seen[0].path.ends_with("/starts"));
    assert_eq!(seen[0].json(), seen[1].json());
    assert_eq!(seen[0].json()["launch"], seen[2].json()["launch"]);
    assert!(seen[3].path.ends_with("/asks"));
    let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
    assert_eq!(calls.lines().count(), 1, "{calls}");
}

fn stamp(at: time::OffsetDateTime) -> String {
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        at.date(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

#[test]
fn manual_push_through_rechecks_the_entry_after_retry_output_blocks() {
    start_blocked_at_push_through_boundary(false);
}

#[test]
fn manual_push_through_rechecks_the_weekly_reset_after_retry_output_blocks() {
    start_blocked_at_push_through_boundary(true);
}

fn start_blocked_at_push_through_boundary(reset_first: bool) {
    use std::io::{Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;

    let op = Operator::new(false, FILES);
    let (account, profile) = if reset_first {
        ("claude:testing", Some(op.claude()))
    } else {
        ("codex", None)
    };
    let boundary = time::OffsetDateTime::now_utc() + time::Duration::seconds(5);
    let later = boundary + time::Duration::minutes(30);
    let (until, reset) = if reset_first {
        (later, boundary)
    } else {
        (boundary, later)
    };
    op.settings_prefix(&format!(
        "push_through = [{{ account = '{account}', until = '{}' }}]",
        stamp(until)
    ));
    op.gauge(
        account,
        profile.as_deref(),
        &weekly(99, Some(&stamp(reset))),
    );
    let api = work_api(op.claim());
    let (mut reader, mut writer) = UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    let padding = [b'x'; 4096];
    let mut written = 0;
    loop {
        match writer.write(&padding) {
            Ok(n) => written += n,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("filling test stderr: {error}"),
        }
    }
    writer.set_nonblocking(false).unwrap();
    let child = op
        .work(&api)
        .stdout(Stdio::piped())
        .stderr(Stdio::from(OwnedFd::from(writer)))
        .spawn()
        .unwrap();
    let read_in_time = wait_for(3, || op.path("gauge-calls").is_file());
    let before = api.requests();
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
        let why = if reset_first {
            "weekly reset has passed"
        } else {
            "entry lapsed"
        };
        assert!(stderr.contains(why), "{stderr}");
        assert!(!stderr.contains("pushed through"), "{stderr}");
        assert!(api.requests().is_empty(), "{stderr}");
    });
}

#[test]
fn lane_only_work_starts_and_claims_the_head_in_a_new_worktree() {
    let op = Operator::new(false, FILES);
    let tip = commit(&op.work, &[("new.txt", "main moved\n")], "Advance main");
    let mut claim = op.claim();
    claim["target"]["base"]["from"] = json!("preflight");
    let api = work_api(claim);
    let out = op.work(&api).output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.requests();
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
    assert_eq!(claim.json()["base"], tip);
    assert!(ask.path.ends_with("/claim-operator/asks"));
    let work = op.clone_of(start);
    assert_eq!(
        sh(&work, &["remote", "get-url", "origin"]),
        op.path("origin.git").to_str().unwrap()
    );
    assert_eq!(sh(&work, &["branch", "--show-current"]), "card/demo/card-1");
    assert_eq!(sh(&work, &["rev-parse", "HEAD"]), op.base);
    assert_eq!(
        std::fs::read_to_string(work.join(".cm/packet-seen")).unwrap(),
        "Do the work.\n"
    );
}

#[test]
fn manual_non_head_is_refused_with_both_cards_before_starting() {
    let op = Operator::new(false, FILES);
    token(&op.tokens, "demo", "run", None);
    let api = StandIn::start(|_, _| (200, demand(&["card-1", "card-2"])));
    let out = op.work(&api).args(["--card", "card-2"]).output().unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let (_, err) = text(&out);
    assert!(err.contains("requested card card-2"), "{err}");
    assert!(err.contains("lane lane-a serves card-1 first"), "{err}");
    assert!(!op.path("clones").exists());
    let seen = api.requests();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/v1/epochs/demo/demand");
}

#[test]
fn a_named_manual_claim_refusal_checks_the_current_head() {
    for recorded in [false, true] {
        let op = Operator::new(false, FILES);
        token(&op.tokens, "demo", "run", None);
        let api = StandIn::start(move |req, n| {
            if req.path.ends_with("/demand") {
                let cards = if !recorded && n == 0 {
                    ["card-2", "card-1"]
                } else {
                    ["card-1", "card-2"]
                };
                (200, demand(&cards))
            } else if req.path.ends_with("/starts") {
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
        assert!(!out.status.success(), "{stdout}\n{stderr}");
        assert!(stderr.contains("requested card card-2"), "{stderr}");
        assert!(stderr.contains("serves card-1 first"), "{stderr}");
        let seen = api.requests();
        assert_eq!(seen.len(), if recorded { 2 } else { 4 });
        assert!(seen[seen.len() - 2].path.ends_with("/claims"));
        assert!(seen.last().unwrap().path.ends_with("/demand"));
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
    let seen = api.requests();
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
        let seen = api.requests();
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
    let sent = api.requests();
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
        let seen = api.requests();
        assert_eq!(seen.len(), 3);
        assert!(seen[2].path.ends_with("/asks"), "{:?}", text(&out));
        assert_eq!(seen[2].json()["reason"], "Written by Codex");
    }
}

fn run_codex(op: &Operator, args: &[&str], script: &str) -> Request {
    op.settings(&json!([&["codex"][..], args].concat()).to_string());
    tool(
        &op.path("bin"),
        "codex",
        &format!("set -eu\ncat > .cm/seen\nprintf '%s\\n' \"$@\" > .cm/args\n{script}"),
    );
    let api = work_api(op.claim());
    let out = op
        .work(&api)
        .arg("--worktree")
        .arg(&op.work)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {:?}", text(&out));
    assert_eq!(
        std::fs::read(op.work.join(".cm/seen")).unwrap(),
        b"Do the work.\n"
    );
    let mut seen = api.requests();
    assert_eq!(seen.len(), 3, "{args:?}: {:?}", text(&out));
    seen.pop().unwrap()
}

#[test]
fn codex_global_options_leave_exec_its_result_and_schema() {
    for prefix in [
        &["-a", "never"][..],
        &["--ask-for-approval=never"],
        &["--search", "--model", "exec", "-c", "key=value"],
    ] {
        let op = Operator::new(false, FILES);
        let args = [prefix, &["exec", "-"]].concat();
        let sent = run_codex(
            &op,
            &args,
            r#"
while [ "$1" != --output-last-message ]; do shift; done
test "$2" = .cm/result.json
test "$3" = --output-schema
test "$4" = .cm/result.schema.json
test -f "$4"
printf '{"ask":"From exec"}' > "$2"
"#,
        );
        assert!(sent.path.ends_with("/asks"), "{:?}", sent.json());
        assert_eq!(sent.json()["reason"], "From exec");
        let expected = [
            prefix,
            &[
                "exec",
                "--output-last-message",
                ".cm/result.json",
                "--output-schema",
                ".cm/result.schema.json",
                "-",
            ],
        ]
        .concat();
        assert_eq!(
            std::fs::read_to_string(op.work.join(".cm/args")).unwrap(),
            expected.join("\n") + "\n"
        );
    }
}

#[test]
fn codex_last_message_paths_are_relative_to_the_worker_or_absolute() {
    for absolute in [false, true] {
        for option in [
            "-o",
            "-o{}",
            "-o={}",
            "--output-last-message",
            "--output-last-message={}",
        ] {
            let op = Operator::new(false, FILES);
            let path = if absolute {
                op.path("last message=1.json")
            } else {
                PathBuf::from("last message=1.json")
            };
            let name = path.to_str().unwrap();
            let joined = option.replace("{}", name);
            let mut args = vec!["exec", &joined];
            if option == joined {
                args.push(name);
            }
            args.push("-");
            let sent = run_codex(
                &op,
                &args,
                r#"
case "$2" in
    -o|--output-last-message) output=$3 ;;
    -o=*) output=${2#-o=} ;;
    -o*) output=${2#-o} ;;
    --output-last-message=*) output=${2#*=} ;;
esac
printf '{"ask":"Named result"}' > "$output"
"#,
            );
            assert!(sent.path.ends_with("/asks"), "{args:?}: {:?}", sent.json());
            assert_eq!(sent.json()["reason"], "Named result");
            if absolute {
                assert!(path.is_file());
            }
        }
    }
}

#[test]
fn codex_can_write_in_a_new_output_directory() {
    let op = Operator::new(false, FILES);
    let sent = run_codex(
        &op,
        &["exec", "-o", "new/last.json", "-"],
        r#"mkdir -p new
printf '{"ask":"Nested"}' > "$3""#,
    );
    assert_eq!(sent.json()["reason"], "Nested");
    assert!(!op.work.join("new/last.json").exists());
}

#[test]
fn codex_exec_alias_accepts_global_and_output_options() {
    let op = Operator::new(false, FILES);
    let sent = run_codex(
        &op,
        &["-a", "never", "e", "-o", "e.json", "-"],
        r#"test "$*" = "-a never e -o e.json -"
printf '{"ask":"Alias"}' > "$5""#,
    );
    assert!(sent.path.ends_with("/asks"), "{:?}", sent.json());
    assert_eq!(sent.json()["reason"], "Alias");
}

#[test]
fn codex_shared_output_cannot_answer_another_claim() {
    let first = Operator::new(false, FILES);
    let second = Operator::new(false, FILES);
    let path = first.path("shared.json");
    let args = ["exec", "-o", path.to_str().unwrap(), "-"];
    first.settings(&json!([&["codex"][..], &args].concat()).to_string());
    tool(
        &first.path("bin"),
        "codex",
        r#"touch "$HOME/running"
# Wait for the second checkout before testing whether the writers overlap.
for i in $(seq 1 300); do test -f "$NEXT/.cm/claim.json" && break; sleep 0.1; done
for i in $(seq 1 100); do test -f "$3" && break; sleep 0.03; done
exit 1"#,
    );
    let api = work_api(first.claim());
    let child = first
        .work(&api)
        .env("NEXT", &second.work)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_for(30, || first.path("running").exists()));
    let sent = run_codex(&second, &args, r#"printf '{"ask":"Second"}' > "$3""#);
    assert_eq!(sent.json()["reason"], "Second");
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = api.requests().pop().unwrap();
    assert!(sent.path.ends_with("/release"), "{:?}", sent.json());
    assert!(
        sent.json()["reason"]
            .as_str()
            .unwrap()
            .contains("left no result")
    );
}

#[test]
fn codex_recovery_leaves_a_live_writer_and_its_claim_alone() {
    live_codex("work");
}

#[test]
fn codex_recovery_leaves_a_live_writer_alone_at_checkout() {
    live_codex("next");
}

fn live_codex(launch: &str) {
    let op = Operator::new(false, FILES);
    tool(
        &op.path("bin"),
        "codex",
        r#"set -eu
if test -f .cm/written; then touch .cm/ran-again; exit 1; fi
printf '{"ask":"Live"}' > "$3"
touch .cm/written
for i in $(seq 1 300); do test ! -f .cm/finish || exit 0; sleep 0.1; done"#,
    );
    let first = work_api(op.claim());
    let child = op
        .work(&first)
        .args(["--launch", "work", "--worktree"])
        .arg(&op.work)
        .args(["--", "codex", "exec", "-o", "last.json", "-"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    assert!(wait_for(30, || op.work.join(".cm/written").exists()));
    let mut claim = op.claim();
    if launch == "work" {
        claim["repeated"] = json!(true);
    } else {
        claim["claim"] = json!("claim-next");
        claim["generation"] = json!(2);
    }
    let replay = work_api(claim);
    let out = op
        .work(&replay)
        .args(["--launch", launch, "--worktree"])
        .arg(&op.work)
        .args(["--", "codex", "exec", "-o", "last.json", "-"])
        .output()
        .unwrap();
    std::fs::write(op.work.join(".cm/finish"), "").unwrap();
    let live = child.wait_with_output().unwrap();
    assert!(live.status.success(), "{:?}", text(&live));
    let sent = first.requests().pop().unwrap();
    assert!(sent.path.ends_with("/asks"), "{:?}", sent.json());
    assert_eq!(sent.json()["reason"], "Live");
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(
        text(&out).1.contains("a worker is still using"),
        "{:?}",
        text(&out)
    );
    if launch == "work" {
        assert_eq!(replay.requests().len(), 1);
        assert!(replay.requests()[0].path.ends_with("/claims"));
    } else {
        assert!(
            replay
                .requests()
                .last()
                .unwrap()
                .path
                .ends_with("/claim-next/release")
        );
    }
    assert!(!op.work.join(".cm/ran-again").exists());
    assert!(!op.work.join("last.json").exists());
}

#[test]
fn codex_recovery_omits_a_locally_ignored_original_from_a_fresh_clone() {
    let op = Operator::new(false, FILES);
    std::fs::write(op.work.join(".git/info/exclude"), "/last.json\n").unwrap();
    std::fs::write(op.work.join("last.json"), "local only").unwrap();
    retry_named_output(&op, "last.json", Retry::FreshAfterKill);
    assert!(!op.path("next/last.json").exists());
    assert_eq!(
        sh(&op.path("next"), &["diff", "--name-only", &op.base, "HEAD"]),
        "src.txt"
    );
}

#[test]
fn codex_recovery_distinguishes_a_named_message_from_a_backup_on_replay() {
    retry_named_output(
        &Operator::new(false, FILES),
        ".cm/codex-output.json",
        Retry::ReplayAfterKill,
    );
}

#[test]
fn codex_recovery_distinguishes_a_named_message_from_a_backup_in_a_fresh_clone() {
    retry_named_output(
        &Operator::new(false, FILES),
        ".cm/codex-output.json",
        Retry::FreshAfterAsk,
    );
}

enum Retry {
    ReplayAfterKill,
    FreshAfterKill,
    FreshAfterAsk,
}

fn retry_named_output(op: &Operator, name: &str, retry: Retry) {
    let fresh = !matches!(retry, Retry::ReplayAfterKill);
    let ask = matches!(retry, Retry::FreshAfterAsk);
    forge(op.dir.path(), OPENS_ONE);
    tool(
        &op.path("bin"),
        "codex",
        r#"set -eu
if grep -q interrupted src.txt; then
    printf '{"summary":"Finish"}' > "$3"
else
    echo interrupted > src.txt
    printf '{"ask":"First"}' > "$3"
    touch .cm/written
    if test -n "$PAUSE"; then exec sleep 30; fi
fi"#,
    );
    let first = work_api(op.claim());
    let args = ["--", "codex", "exec", "-o", name, "-"];
    let mut child = op
        .work(&first)
        .args(["--launch", "work", "--worktree"])
        .arg(&op.work)
        .args(args)
        .env("PAUSE", if ask { "" } else { "yes" })
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    if ask {
        assert!(child.wait().unwrap().success());
        assert!(first.requests().last().unwrap().path.ends_with("/asks"));
    } else {
        assert!(wait_for(30, || op.work.join(".cm/written").exists()));
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let mut claim = op.claim();
    let work = if fresh {
        claim["claim"] = json!("claim-next");
        claim["generation"] = json!(2);
        op.path("next")
    } else {
        op.work.clone()
    };
    let api = work_api(claim);
    let mut cmd = op.work(&api);
    if fresh {
        cmd.arg("--attempts-in").arg(op.dir.path());
    }
    let out = cmd
        .arg("--launch")
        .arg(if fresh { "next" } else { "work" })
        .arg("--worktree")
        .arg(&work)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let sent = api.requests().pop().unwrap();
    assert!(sent.path.ends_with("/result"), "{:?}", sent.json());
    if fresh {
        assert_eq!(
            std::fs::read_to_string(op.work.join(name)).unwrap(),
            r#"{"ask":"First"}"#
        );
    }
}

#[test]
fn codex_killed_before_collection_restarts_the_same_launch() {
    interrupted_codex("work", false);
}

#[test]
fn codex_killed_before_collection_recovers_before_committing_leftovers() {
    interrupted_codex("next", false);
}

#[test]
fn codex_killed_before_collection_recovers_in_a_fresh_clone() {
    interrupted_codex("next", true);
    interrupted_codex("ignored", true);
}

fn interrupted_codex(launch: &str, fresh: bool) {
    for existing in [false, true] {
        let files = [FILES, &[("last.json", "original\n")]].concat();
        let op = Operator::new(false, if existing { &files } else { FILES });
        forge(op.dir.path(), OPENS_ONE);
        tool(
            &op.path("bin"),
            "codex",
            r#"set -eu
if [ "$IGNORE" = ignored ]; then echo /last.json >> .git/info/exclude; fi
echo interrupted > src.txt
printf '{"summary":"First run"}' > "$3"
touch .cm/written
exec sleep 30"#,
        );
        let first = work_api(op.claim());
        let mut child = op
            .work(&first)
            .env("IGNORE", launch)
            .args(["--launch", "work", "--worktree"])
            .arg(&op.work)
            .args(["--", "codex", "exec", "-o", "last.json", "-"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let ready = wait_for(30, || op.work.join(".cm/written").is_file());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(ready, "the harness did not write a message");
        let mut claim = op.claim();
        if launch != "work" {
            claim["claim"] = json!("claim-next");
            claim["generation"] = json!(2);
        }
        let next = work_api(claim);
        let work = if fresh {
            op.path("next")
        } else {
            op.work.clone()
        };
        let mut cmd = op.work(&next);
        if fresh {
            cmd.arg("--attempts-in").arg(op.dir.path());
        }
        tool(
            &op.path("bin"),
            "codex",
            r#"set -eu
echo done > other.txt
printf '{"summary":"Finish"}' > "$3""#,
        );
        let out = cmd
            .args(["--launch", launch, "--worktree"])
            .arg(&work)
            .args(["--", "codex", "exec", "-o", "last.json", "-"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let sent = next.requests().pop().unwrap();
        assert!(sent.path.ends_with("/result"), "{:?}", sent.json());
        assert_eq!(
            sh(&work, &["diff", "--name-only", &op.base, "HEAD"]),
            "other.txt\nsrc.txt"
        );
        assert!(
            sh(
                &work,
                &[
                    "log",
                    "--format=%s",
                    &format!("{}..HEAD", op.base),
                    "--",
                    "last.json"
                ]
            )
            .is_empty()
        );
        if existing {
            assert_eq!(
                std::fs::read(work.join("last.json")).unwrap(),
                b"original\n"
            );
        } else {
            assert!(!work.join("last.json").exists());
        }
        if fresh {
            assert_eq!(
                std::fs::read_to_string(op.work.join("last.json")).unwrap(),
                r#"{"summary":"First run"}"#
            );
        }
    }
}

#[test]
fn codex_last_message_stays_out_of_the_submission_even_when_the_worker_wrote_the_result() {
    for existing in [false, true] {
        let files = [FILES, &[("last.json", "original\n")]].concat();
        let op = Operator::new(false, if existing { &files } else { FILES });
        forge(op.dir.path(), OPENS_ONE);
        let sent = run_codex(
            &op,
            &["exec", "-o", "last.json", "-"],
            r#"
echo changed > src.txt
printf '{"summary":"Change src"}' > .cm/result.json
echo 'other text' > last.json
"#,
        );
        assert!(sent.path.ends_with("/result"), "{:?}", sent.json());
        assert_eq!(sh(&op.work, &["log", "-1", "--format=%s"]), "Change src");
        assert_eq!(
            sh(&op.work, &["diff", "--name-only", &op.base, "HEAD"]),
            "src.txt"
        );
        if existing {
            assert_eq!(
                std::fs::read(op.work.join("last.json")).unwrap(),
                b"original\n"
            );
        }
    }
}

#[test]
fn codex_must_write_the_named_result_this_run() {
    for (script, expected) in [
        ("exit 0", "left no result"),
        ("exit 1", "left no result"),
        (
            r#"printf '{"ask":' > "$5"; kill -KILL "$$""#,
            "does not match",
        ),
        (
            r#"printf '{"ask":"Current"}' > "$5"; kill -KILL "$$""#,
            "Current",
        ),
    ] {
        let op = Operator::new(false, FILES);
        let path = op.path("earlier.json");
        let earlier = r#"{"ask":"Earlier"}"#;
        std::fs::write(&path, earlier).unwrap();
        let sent = run_codex(
            &op,
            &["-a", "never", "exec", "-o", path.to_str().unwrap(), "-"],
            script,
        );
        let endpoint = if expected == "Current" {
            "/asks"
        } else {
            "/release"
        };
        assert!(sent.path.ends_with(endpoint), "{:?}", sent.json());
        assert!(
            sent.json()["reason"].as_str().unwrap().contains(expected),
            "{:?}",
            sent.json()
        );
        if expected == "left no result" {
            assert_eq!(std::fs::read_to_string(path).unwrap(), earlier);
        }
    }
}

#[test]
fn codex_only_gets_result_options_for_the_exec_subcommand() {
    for args in [
        &["--", "exec"][..],
        &["-m", "exec"],
        &["--model", "exec", "review", "-"],
        &["resume", "exec"],
        &["-a", "never", "review", "exec"],
    ] {
        let op = Operator::new(false, FILES);
        let sent = run_codex(
            &op,
            args,
            r#"printf '{"ask":"Unchanged"}' > .cm/result.json"#,
        );
        assert!(sent.path.ends_with("/asks"));
        assert_eq!(
            std::fs::read_to_string(op.work.join(".cm/args")).unwrap(),
            args.join("\n") + "\n"
        );
    }

    // Neither the model named exec nor the prompt that looks like -o is an option.
    let op = Operator::new(false, FILES);
    let sent = run_codex(
        &op,
        &[
            "-m",
            "exec",
            "exec",
            "--output-schema=custom",
            "--",
            "-oprompt",
        ],
        r#"
test "$*" = "-m exec exec --output-last-message .cm/result.json --output-schema=custom -- -oprompt"
printf '{"ask":"From exec"}' > "$5"
"#,
    );
    assert!(sent.path.ends_with("/asks"), "{:?}", sent.json());
}

#[test]
fn a_restarted_launch_reuses_its_unchecked_clone_without_reading_demand_again() {
    let op = Operator::new(false, FILES);
    token(&op.tokens, "demo", "run", None);
    let mut claim = op.claim();
    claim["repeated"] = json!(true);
    let api = StandIn::start(move |req, n| match n {
        0 => (200, demand(&["card-1"])),
        1 => started(req),
        2 => (503, problem("store", "claim reply was lost")),
        3 => (200, claim.to_string()),
        _ => (200, receipt("asked")),
    });
    let out = op
        .work(&api)
        .args(["--card", "card-1"])
        .env("CM_PATIENCE_SECONDS", "0")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let seen = api.requests();
    assert_eq!(seen.len(), 3, "{:?}", text(&out));
    let start = &seen[1];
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
    let seen = api.requests();
    assert_eq!(seen.len(), 5);
    assert_eq!(seen[2].path, seen[3].path);
    assert_eq!(seen[2].json()["launch"], seen[3].json()["launch"]);
    assert_eq!(seen[2].json()["card"], seen[3].json()["card"]);
    assert_eq!(seen[2].json()["base"], op.base);
    assert_eq!(seen[3].json()["base"], tip);
    assert!(seen[4].path.ends_with("/asks"));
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
printf 'A rule\n' > recipe.md
printf '{"summary":"Add a rule","adopt":["rule/example=recipe.md"]}\n' > .cm/result.json
"#,
    );
    let claim = op.claim();
    let store = std::sync::Mutex::new(Store::default());
    let api = StandIn::start(move |req, n| match n {
        0 => (200, demand(&["card-1"])),
        1 => started(req),
        2 => (503, problem("store", "claim reply was lost")),
        3 => (503, problem("store", "claim reply was lost again")),
        4 => (200, claim.to_string()),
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
    let seen = api.requests();
    assert_eq!(seen.len(), 3);
    assert!(work.join(".git").is_dir());
    assert!(!work.join("src.txt").exists());
    let started = seen[1].json();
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
    let seen = api.requests();
    assert_eq!(seen[2].path, seen[3].path);
    assert!(seen[2].path.ends_with("/claims"));
    assert_eq!(seen[2].json()["launch"], launch);
    assert_eq!(seen[2].json(), seen[3].json());
    assert_eq!(seen[3].path, seen[4].path);
    assert_eq!(seen[3].json(), seen[4].json());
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
fn printed_retry_checks_the_current_profile_harness_and_push_through() {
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
    let seen = api.requests();
    assert_eq!(seen.len(), 2);
    assert!(seen[0].path.ends_with("/starts"));
    assert!(seen[1].path.ends_with("/claims"));
    assert_eq!(seen[0].json()["launch"], seen[1].json()["launch"]);
    let work = op.clone_of(&seen[0]);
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
            err.contains(&format!("{account} held (99% weekly")),
            "{err}"
        );
        assert_eq!(api.requests().len(), 2);
        assert!(!work.join(".cm").exists());
    }
    std::fs::write(
        &settings,
        format!("push_through = [{{ account = 'claude:testing', until = '{reset}' }}]\n{config}"),
    )
    .unwrap();
    let out = op.retry(&api, &retry);
    assert!(out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("claude:testing pushed through"));
    let seen = api.requests();
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[2].path, seen[1].path);
    assert_eq!(seen[2].json(), seen[1].json());
    assert!(seen[3].path.ends_with("/asks"));
    assert!(work.join(".cm/packet-seen").is_file());
    let calls = std::fs::read_to_string(op.path("gauge-calls")).unwrap();
    assert_eq!(calls.lines().count(), 5, "{calls}");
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
            .env("CLAUDE_CONFIG_DIR", "caller")
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            std::fs::read_to_string(work.join(".cm/profile")).unwrap(),
            "caller\n"
        );
        assert!(!op.path("gauge-calls").exists());
        let seen = api.requests();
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
    let seen = api.requests();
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
    let mut claim = op.claim();
    claim["target"]["pull"] = json!(7);
    let api = work_api(claim);
    let out = op
        .work(&api)
        .env("CM_RUN_WORKER_LAUNCH", "recorded")
        .args(["--launch", "recorded", "--card", "card-1", "--direct", "--worktree"])
        .arg(&op.work)
        .args([
            "--", "sh", "-c",
            r#"printf 'change\n' > src.txt; printf '{"summary":"Change the file"}\n' > .cm/result.json"#,
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let seen = api.requests();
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
        let ready = wait_for(10, || work.join(".cm/worker-base").is_file());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(ready, "the harness did not run");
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
        let seen = api.requests();
        assert_eq!(seen.len(), 1, "{:?}", text(&out));
        assert!(seen[0].path.ends_with("/claims"));
    }
}

#[test]
fn direct_work_reads_base_after_start_and_keeps_it_as_the_submission_floor() {
    for missing in [false, true] {
        let op = Operator::new(true, &[FILES, &[DIRECT_GRANT]].concat());
        let source = op.work.clone();
        op.settings(r#"["sh", "-c", "touch .cm/worker-ran; exec sleep 30"]"#);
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
        let ready = wait_for(10, || work.join(".cm/worker-ran").is_file());
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(ready, "the harness did not run");
        assert_eq!(sh(&work, &["rev-parse", "HEAD"]), op.base);
        assert!(sh(&work, &["branch", "--show-current"]).is_empty());
        let tip = std::fs::read_to_string(advance).unwrap();
        let seen = api.requests();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].json()["base"], tip);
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
        assert_eq!(api.requests().len(), 2);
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
        let seen = api.requests();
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
    let seen = api.requests();
    assert_eq!(seen.len(), 3);
    assert!(seen[0].path.ends_with("/starts"));
    assert_eq!(seen[0].path, seen[1].path);
    assert_eq!(seen[0].json(), seen[1].json());
    assert!(seen[2].path.ends_with("/claims"));
    assert_eq!(seen[2].json()["launch"], seen[0].json()["launch"]);
    assert!(!op.clone_of(&seen[0]).join(".cm").exists());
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
    let seen = api.requests();
    assert_eq!(seen.len(), 3);
    assert!(seen[2].path.ends_with("/release"));
}

#[test]
fn invalid_runner_settings_and_failed_clone_leave_no_start() {
    let op = Operator::new(false, FILES);
    let api = work_api(op.claim());
    let settings = op.path("config/cm/settings.toml");
    std::fs::write(&settings, "").unwrap();
    let out = op.work(&api).output().unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    let err = text(&out).1;
    for missing in ["no worktrees", "no origin", "has no command"] {
        assert!(err.contains(missing), "{err}");
    }
    op.settings(r#"["harness"]"#);
    let invalid = std::fs::read_to_string(&settings)
        .unwrap()
        .replace("origin.git", "missing.git");
    std::fs::write(&settings, invalid).unwrap();
    let work = op.path("worktree");
    let out = op.work(&api).arg("--worktree").arg(&work).output().unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert!(text(&out).1.contains("missing.git"));
    assert!(!work.exists());
    assert!(api.requests().is_empty());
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
            api.requests().last().unwrap().path,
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
        api.requests()[1].path,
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
    assert_eq!(api.requests().len(), 2);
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
        let seen = api.requests();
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
fn manual_base_retry_releases_a_mismatched_origin_without_running() {
    for args in MANUAL_ARGS {
        let op = Operator::new(false, FILES);
        op.settings_prefix(&format!(
            "[repositories]\n'o/r' = {:?}",
            op.path("other.git")
        ));
        let claim = op.claim();
        let api = StandIn::start(move |req, _| {
            if req.path.ends_with("/starts") {
                started(req)
            } else if req.path.ends_with("/claims") {
                if req.json().get("base").is_none() {
                    return (409, problem("no_base", "a work card needs a base"));
                }
                (200, claim.to_string())
            } else {
                (200, receipt("released"))
            }
        });
        let out = op.work(&api).args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?}: {:?}", text(&out));
        let seen = api.requests();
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
    let mapped = format!("[repositories]\n'o/r' = '{invalid}'\n");
    for (fallback, table, errors) in [
        (true, "", 1),
        (true, "[repositories]\n", 1),
        (false, mapped.as_str(), 1),
        (true, mapped.as_str(), 2),
    ] {
        let mut config = settings.clone();
        if fallback {
            config = config.replace(op.path("origin.git").to_str().unwrap(), invalid);
        }
        config.push_str(table);
        std::fs::write(&path, config).unwrap();
        for args in MANUAL_ARGS {
            let out = op.work(&api).args(args).output().unwrap();
            let err = text(&out).1;
            assert!(!out.status.success(), "{args:?}: {err}");
            assert!(!op.path("git-called").exists(), "{err}");
            assert!(!err.contains("userinfo"), "{err}");
            assert_eq!(err.matches("inline credentials").count(), errors, "{err}");
            assert!(!op.path("gauge-calls").exists());
            assert!(api.requests().is_empty());
        }
    }
}

#[test]
fn kitless_work_creates_an_unpinned_branch_at_fetched_main() {
    for lane in ["person", "script"] {
        for (repeated, missing) in [(false, true), (true, true), (true, false)] {
            let op = Operator::new(false, FILES);
            op.kitless(lane, false);
            op.settings_prefix("[repositories]");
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
            let seen = api.requests();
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
            r#"
cat > .cm/packet-seen
printf '{"verdict":"accept","findings":[]}' > .cm/result.json
"#,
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
        let seen = api.requests();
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
        let seen = api.requests();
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
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(sh(&dir, &["rev-parse", "HEAD"]), tip);
        assert!(sh(&dir, &["branch", "--show-current"]).is_empty());
        assert_eq!(std::fs::read(dir.join(".cm/packet-seen")).unwrap(), b"");
        assert!(!op.path("gauge-calls").exists());
        assert!(api.requests()[1].path.ends_with("/asks"));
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
    let dir = op.path("clones/recorded");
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
        let seen = api.requests();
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
        let mut claim = op.claim();
        claim["repeated"] = json!(true);
        let api = StandIn::start(move |req, n| match n {
            0 => started(req),
            1 => (409, problem("no_base", "a work card needs a base")),
            2 => (503, problem("store", "lost the claim reply")),
            3 => (200, claim.to_string()),
            _ => (200, receipt("released")),
        });
        let out = op
            .work(&api)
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
        let seen = api.requests();
        assert_eq!(seen.len(), 5, "{:?}", text(&out));
        assert_eq!(seen[2].json(), seen[3].json());
        assert!(seen[4].path.ends_with("/release"));
        assert_eq!(seen[4].json()["setup"], true);
        assert!(text(&out).1.contains("o/r maps to"));
        assert!(!op.clone_of(&seen[0]).join(".cm/packet-seen").exists());
    }
}
