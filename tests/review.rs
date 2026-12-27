//! Standalone reviews need a model kit and a gauge, but no claim, API or work token.

#![allow(clippy::disallowed_methods)]
mod common;

use std::fs;
use std::process::Command;

use common::{RunStore, StandIn, cm_command, commit, problem, repository, sh, text, token, tool};
use serde_json::{Value, json};

const PERMISSIONS: &str = r#"
trusted = ["The folder /srv/example is ours."]
stop = ["Starting a \"release\"."]
look_at = [["git", "push"]]
"#;

struct Review {
    home: tempfile::TempDir,
    base: String,
    previous: String,
    head: String,
}

impl Review {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path();
        let work = repository(root, &[("a", "old\n")]);
        let base = sh(&work, &["rev-parse", "HEAD"]);
        let previous = commit(&work, &[("a", "early\n")], "first");
        let head = commit(&work, &[("b", "first line\nnew line\n")], "second");
        // The PR need not be at the clone's initial HEAD.
        commit(&work, &[("later", "unrelated")], "later");
        let config = root.join("cm");
        fs::create_dir(&config).unwrap();
        fs::create_dir(root.join(".claude-test")).unwrap();
        fs::write(config.join("config.toml"), "epoch = 'example'").unwrap();
        let mut table = String::from("[files]\n\"template/review\" = 'review.md'\n");
        for (lane, harness, model) in [
            ("review-gpt", "codex-exec", "sample"),
            ("other", "claude-print", "claude-sample"),
        ] {
            table.push_str(&format!(r#"
[[lanes]]
worker = "model"
kit = {{ harness = "{harness}", model = "{model}", effort = "high", recipe = {{ template = "review", rules = [], skills = [] }} }}
limits = {{ capacity = 1, lease = 3600, attempts = 3 }}
lane = {{ name = "{lane}", asks = 2, preflight = false, after = [], adopts = false }}
"#));
        }
        fs::write(config.join("lanes.toml"), table).unwrap();
        common::github(root, &root.join("github"), "o/r", &root.join("origin.git"));
        fs::write(config.join("settings.toml"), r#"
[harnesses]
codex-exec = ["codex", "exec", "-o", "stale", "--output-schema=earlier", "{permissions}", "{model}", "{effort}", "-"]
claude-print = ["claude", "-p", "{permissions}", "{model}", "{effort}"]
[lanes.other]
profiles = ["test"]
[prices.sample]
input = 1.0
cached_input = 0.5
cache_write = 1.5
output = 2.0
"#).unwrap();
        fs::write(root.join("permissions.toml"), PERMISSIONS).unwrap();
        let settings = json!({"env": {"TOKEN": "made-up-secret-7"}});
        fs::write(root.join("claude-settings.json"), settings.to_string()).unwrap();
        fs::write(root.join("brief"), "Check the new line.").unwrap();
        fs::write(root.join("prior"), "Earlier finding.").unwrap();
        let bin = root.join("bin");
        tool(
            &bin,
            "codexbar",
            r#"set -eu
echo "$*" >> "$HOME/gauges"
printf '[{"usage":{"secondary":{"usedPercent":%s}}}]\n' "${USED:-1}"
"#,
        );
        tool(
            &bin,
            "gh",
            r#"set -eu
test "$*" = "pr view 7 -R o/r --json baseRefOid,headRefOid"
printf '{"baseRefOid":"%s","headRefOid":"%s"}\n' "$BASE" "$HEAD"
"#,
        );
        for name in ["codex", "claude"] {
            tool(
                &bin,
                name,
                r#"set -eu
case "$*" in "auth status"|"login status") exit 2 ;; esac
test "$(git rev-parse HEAD)" = "$HEAD"
test ! -e later
test ! -e .cm/claim.json
test -s .cm/result.schema.json
pwd >> "$HOME/dirs"
echo "$*" > "$HOME/args"
ps -ww -o args= -p "$PPID" > "$HOME/cm-args"
git status --porcelain > "$HOME/status"
if [ -f .codex/rules/cm.rules ]; then cp .codex/rules/cm.rules "$HOME/rules"; fi
cat > "$HOME/packet"
quoted=$(printf '%s\n' "$RESULT" | sed 's/[\\"]/\\&/g' | awk '{printf "%s%s", s, $0; s="\\n"}')
case "${LATE:-}" in
    result|receipt) echo existing > "$HOME/out/$LATE.json" ;;
    git) mv .git .git-away ;;
    output) mv "$HOME/out" "$HOME/moved"; echo occupied > "$HOME/out" ;;
esac
case "$0" in
    *claude)
        test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-test"
        format=text verbose= previous=
        for arg; do
            if [ "$previous" = --output-format ]; then format=$arg; fi
            if [ "$previous" = --settings ]; then
                cat "$arg" > "$HOME/settings"
                ls -l "$arg" | cut -c1-10 > "$HOME/mode"
            fi
            case "$arg" in
                --output-format=*) format=${arg#*=} ;;
                --verbose) verbose=1 ;;
            esac
            previous=$arg
        done
        reply='{"type":"result","session_id":"session-a","result":"'$quoted'","usage":{"input_tokens":10,"cache_creation_input_tokens":2,"cache_read_input_tokens":1,"output_tokens":3},"total_cost_usd":0.25}'
        # LAST stands in for whatever a wrapper or a stopped run prints last.
        if [ -n "${LAST:-}" ]; then printf '%s\n' "$LAST"
        else case "$format$verbose" in
            text*) printf '%s\n' "$RESULT" ;;
            json) printf '%s\n' "$reply" ;;
            json1) printf '[{"type":"system"},%s]\n' "$reply" ;;
            stream-json1) printf '{"type":"system"}\n%s\n' "$reply" ;;
            *) echo "stream-json needs --verbose" >&2; exit 1 ;;
        esac; fi
        if [ -n "${INTERRUPT:-}" ]; then kill -INT "$PPID"; sleep 10; fi
        exit "${EXIT:-0}"
        ;;
    *)
        # As Codex does, it takes each option once and leaves its last message only where told.
        given=" " to= json= previous=
        for arg; do
            case "$previous" in -o|--output-last-message) to=$arg ;; esac
            case "$arg" in
                -o|--output-last-message) option=-o ;;
                --output-schema|--json) option=$arg ;;
                *) option= ;;
            esac
            case "$given" in *" ${option:-none} "*) echo "$arg given twice" >&2; exit 2 ;; esac
            given="$given$option "
            if [ "$arg" = --json ]; then json=1; fi
            previous=$arg
        done
        events() { if [ -n "$json" ]; then printf '%s\n' "$@"; fi; }
        events '{"type":"thread.started","thread_id":"sample-thread"}'
        if [ "${INTERRUPT:-}" != early ]; then
            events '{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Reading it."}}'
        fi
        # Without an answer the turn never completes.
        if [ "$RESULT" != none ]; then
            if [ "${INTERRUPT:-}" != early ]; then
                events '{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"'"$quoted"'"}}'
            fi
            events '{"type":"turn.completed","usage":{"input_tokens":20,"cached_input_tokens":4,"output_tokens":10}}'
            if [ "${INTERRUPT:-}" = early ]; then kill -INT "$PPID"; sleep 10; fi
            if [ -n "$to" ]; then printf '%s\n' "$RESULT" > "$to"; fi
        fi
        if [ -n "${INTERRUPT:-}" ]; then kill -INT "$PPID"; sleep 10; fi
        if [ -n "${EDIT:-}" ]; then echo edited >> a; fi
        if [ -n "${LEAVE:-}" ]; then echo built > output; fi
        exit "${EXIT:-0}"
        ;;
esac
"#,
            );
        }
        Self {
            home,
            base,
            previous,
            head,
        }
    }

    fn command(&self, out: &str) -> Command {
        let root = self.home.path();
        let mut cmd = cm_command();
        cmd.env_clear()
            .current_dir(root)
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root)
            .env("XDG_STATE_HOME", root)
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    root.join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("BASE", &self.base)
            .env("HEAD", &self.head)
            .env(
                "RESULT",
                r#"{"verdict":"accept","findings":[],"blocked":null}"#,
            )
            .args([
                "review", "--json", "--repo", "o/r", "--brief", "brief", "--out", out,
            ]);
        cmd
    }

    fn read(&self, path: &str) -> String {
        fs::read_to_string(self.home.path().join(path)).unwrap()
    }

    fn json(&self, path: &str) -> Value {
        serde_json::from_str(&self.read(path)).unwrap()
    }

    fn files(&self, folder: &str) -> Vec<String> {
        fs::read_dir(self.home.path().join(folder))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Give the Claude kit more options.
    fn claude_options(&self, options: &str) {
        let settings = self.read("cm/settings.toml");
        let given = settings.replace(
            r#""claude", "-p""#,
            &format!(r#""claude", "-p", {options}"#),
        );
        assert_ne!(given, settings);
        fs::write(self.home.path().join("cm/settings.toml"), given).unwrap();
    }

    /// Give Codex another harness line.
    fn codex_line(&self, line: &str) {
        let settings = self.read("cm/settings.toml");
        let lines: Vec<_> = (settings.lines())
            .map(|old| match old.starts_with("codex-exec") {
                true => format!("codex-exec = {line}"),
                false => old.to_owned(),
            })
            .collect();
        fs::write(self.home.path().join("cm/settings.toml"), lines.join("\n")).unwrap();
    }

    fn success(&self, folder: &str, args: &[&str]) -> Value {
        self.receipt(folder, self.command(folder).args(args))
    }

    fn receipt(&self, folder: &str, command: &mut Command) -> Value {
        let out = command.output().unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let receipt = self.json(&format!("{folder}/receipt.json"));
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            receipt
        );
        assert_eq!(receipt["repo"], "o/r");
        assert_eq!(receipt["base"], self.base);
        assert_eq!(receipt["head"], self.head);
        assert_eq!(receipt["gating"], true);
        let spend = self.read("cm/spend.jsonl");
        let last: Value = serde_json::from_str(spend.lines().last().unwrap()).unwrap();
        assert_eq!(receipt["spend"], last);
        assert_eq!(last["epoch"], "example");
        assert_eq!(last["card"], format!("review.o.r.{}", &self.head[..12]));
        let model = if last["harness"] == "claude-print" {
            "claude-sample"
        } else {
            "sample"
        };
        assert_eq!(last["model"], model);
        assert_eq!(last["effort"], "high");
        assert!(self.read("args").contains("sample high"));
        assert_eq!(self.read("status"), "");
        receipt
    }
}

fn fix() -> Value {
    json!({"verdict":"fix","findings":[{"row":"new","text":"missing test"}],"blocked":null})
}

#[test]
fn range_and_pull_pin_the_review_and_embed_the_appended_spend() {
    let r = Review::new();
    let range = r.success("range", &["--range", "main~3..main~1"]);
    assert_eq!(range["range"], format!("{}..{}", r.base, r.head));
    assert_eq!(range["verdict"], "ACCEPT");
    assert_eq!(range["spend"]["lane"], "review-gpt");
    assert_eq!(range["spend"]["harness"], "codex-exec");
    assert_eq!(range["spend"]["usage"]["cached_input_tokens"], 4);
    assert_eq!(range["spend"]["cost_usd"], 0.000038);
    assert_eq!(range["spend"]["session_id"], "sample-thread");
    assert_eq!(
        r.json("range/result.json"),
        json!({"verdict":"accept","findings":[],"blocked":null})
    );
    for arg in [
        "--strict-config -s danger-full-access -c approval_policy=\"on-request\"",
        "The folder /srv/example is ours.",
        "--json",
        "--output-schema .cm/result.schema.json",
        "--output-last-message .cm/result.json",
    ] {
        assert!(r.read("args").contains(arg), "{arg}");
    }
    assert!(!r.read("args").contains("stale") && !r.read("args").contains("earlier"));
    let rule = r#"prefix_rule(pattern=["git","push"], decision="prompt")"#;
    assert!(r.read("rules").contains(rule));
    for part in [
        "Check the new line.",
        "Read it first, cite it directly, and don't fetch the diff again.",
        "diff --git a/a",
        "+new line",
        "     2\tnew line",
    ] {
        assert!(r.read("packet").contains(part), "{part}");
    }
    let pull = r.receipt(
        "pr",
        r.command("pr").env("RESULT", fix().to_string()).args([
            "--pull",
            "7",
            "--lane",
            "other",
            "--round",
            "2",
            "--prev-head",
            &r.previous,
            "--findings",
            "prior",
        ]),
    );
    assert_eq!(
        pull.as_object().unwrap().keys().collect::<Vec<_>>(),
        range.as_object().unwrap().keys().collect::<Vec<_>>()
    );
    assert_eq!(pull["pull"], 7);
    assert_eq!(pull["prev_head"], r.previous);
    assert_eq!(pull["verdict"], "FIX REQUIRED");
    assert_eq!(pull["spend"]["session_id"], "session-a");
    assert_eq!(pull["spend"]["cost_usd"], 0.25);
    assert_eq!(pull["spend"]["usage"]["cache_write_input_tokens"], 2);
    assert_ne!(pull["spend"]["launch"], range["spend"]["launch"]);
    assert_eq!(
        r.json("pr/result.json")["findings"],
        json!([{"row":"new","text":"missing test"}])
    );
    let args = r.read("args");
    let folder = r.read("dirs").lines().last().unwrap().to_owned();
    let folder = folder.strip_prefix("/private").unwrap_or(&folder);
    let (before, file) = args.split_once(" --settings ").unwrap();
    assert!(before.ends_with("-p --permission-mode auto --setting-sources project"));
    let file = file.split(' ').next().unwrap();
    let file = file.strip_prefix("/private").unwrap_or(file);
    assert_eq!(file, format!("{folder}/.cm/claude-settings.json"));
    let settings = r.json("settings");
    assert_eq!(settings["env"]["TOKEN"], "made-up-secret-7");
    assert_eq!(
        settings["autoMode"]["environment"],
        json!(["$defaults", "The folder /srv/example is ours."])
    );
    assert_eq!(r.read("mode"), "-rw-------\n");
    for args in [&args, &r.read("cm-args")] {
        assert!(
            !args.contains("secret") && !args.contains("--tools"),
            "{args}"
        );
    }
    let packet = r.read("packet");
    assert!(packet.contains("Earlier finding.") && packet.contains(&r.previous));
    assert!(!packet.contains("diff --git a/a"));
    assert!(packet.find("`b` at the head").unwrap() < packet.find("`a` at the head").unwrap());
    assert_eq!(r.read("cm/spend.jsonl").lines().count(), 2);
    let attempts = cm_command()
        .env_clear()
        .env("XDG_STATE_HOME", r.home.path())
        .args(["spend", "attempts", "--json"])
        .output()
        .unwrap();
    assert!(attempts.status.success(), "{:?}", text(&attempts));
    let rows: Vec<Value> = serde_json::from_slice(&attempts.stdout).unwrap();
    assert_eq!(rows.len(), 2);
    for receipt in [&range, &pull] {
        let attempt = rows
            .iter()
            .find(|row| row["launch"] == receipt["spend"]["launch"])
            .unwrap();
        assert_eq!(attempt["stage"], "review");
        assert_eq!(attempt["status"], "terminal");
        assert_eq!(attempt["requested"]["model"], receipt["spend"]["model"]);
    }
    let dirs = r.read("dirs");
    let paths: Vec<_> = dirs.lines().collect();
    assert_ne!(paths[0], paths[1]);
    assert!(paths.iter().all(|p| !std::path::Path::new(p).exists()));
    let retry = r.command("range").args(["--pull", "7"]).output().unwrap();
    assert!(!retry.status.success());
    assert_eq!(r.json("range/receipt.json"), range);
}

#[test]
fn each_review_reaches_the_api_once_under_a_name_that_is_an_id() {
    use std::io::Write;
    let r = Review::new();
    let root = r.home.path();
    let tokens = root.join("tokens");
    token(&tokens, "example", "work", Some("review-gpt"));
    let store = RunStore::default();
    let api = StandIn::start(move |req, n| match n {
        // The second review's own send fails.
        1 => (503, problem("store", "offline")),
        _ => store.answer(req),
    });
    let with_api = |mut command: Command| {
        command.env("CM_API", &api.url).env("CM_TOKEN_DIR", &tokens);
        command
    };
    let args = ["--range", "main~3..main~1"];
    let sent = r.receipt("sent", with_api(r.command("sent")).args(args));
    let kept = r.receipt("kept", with_api(r.command("kept")).args(args));

    // As cm wrote a review before it sent runs.
    let old = json!({"epoch":"example","card":"review:o/r@abc","lane":"review-gpt",
        "launch":"old","harness":"codex-exec","model":"sample","effort":"high",
        "session_id":null,"ended_at":42,"usage":null,"cost_usd":null});
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(root.join("cm/spend.jsonl"))
        .unwrap();
    writeln!(file, "{old}").unwrap();
    for stored in [2, 0] {
        let mut push = with_api(cm_command());
        let out = push
            .env("HOME", root)
            .env("XDG_CONFIG_HOME", root)
            .env("XDG_STATE_HOME", root)
            .args(["spend", "push", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            json!({"stored":stored,"unsent":0})
        );
    }

    let posts: Vec<Value> = api.requests().iter().map(|req| req.json()).collect();
    assert_eq!(posts.len(), 4);
    assert_eq!(posts[1], posts[2]);
    let name = format!("review.o.r.{}", &r.head[..12]);
    for (run, receipt) in [(&posts[0], &sent), (&posts[1], &kept)] {
        assert_eq!(run["id"], receipt["spend"]["delivery"]["id"]);
        assert_eq!(run["card"], name);
        assert_eq!(run["stage"], "review-gpt");
        assert_eq!(run["session"], "sample-thread");
        assert_eq!(run["record"][1]["usage"]["input_tokens"], 20);
        for absent in ["generation", "pins"] {
            assert_eq!(run.get(absent), None);
            assert_eq!(receipt["spend"]["delivery"][absent], Value::Null);
        }
    }
    assert_eq!(posts[3]["card"], "review.o.r.abc");
}

#[test]
fn round_inputs_and_ceiling_are_checked_before_clone() {
    let r = Review::new();
    tool(
        &r.home.path().join("bin"),
        "git",
        "touch \"$HOME/git-called\"; exit 1",
    );
    for extra in [
        &[][..],
        &["--findings", "prior"],
        &["--prev-head", &r.previous],
    ] {
        let out = r
            .command("out")
            .args(["--pull", "7", "--round", "2"])
            .args(extra)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(text(&out).1.contains("--prev-head and --findings"));
    }
    for (lane, ceiling) in [("review-gpt", "95"), ("other", "90")] {
        let out = r
            .command("out")
            .args(["--pull", "7", "--lane", lane])
            .env("USED", ceiling)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            text(&out).1.contains(&format!("ceiling {ceiling}%")),
            "{:?}",
            text(&out)
        );
    }
    assert!(!r.home.path().join("git-called").exists());
    assert!(!r.home.path().join("out").exists());
    assert_eq!(r.read("gauges").lines().count(), 2);
}

#[test]
fn failed_blocked_invalid_or_editing_runs_are_charged_without_a_receipt() {
    let r = Review::new();
    for (key, value, why) in [
        ("EXIT", "2", "harness ended"),
        (
            "EDIT",
            "true",
            "the reader changed HEAD or a file Git tracks",
        ),
        ("RESULT", "{}", "invalid review result"),
        (
            "RESULT",
            r#"{"verdict":"fix","findings":[],"blocked":null}"#,
            "at least one finding",
        ),
        (
            "RESULT",
            r#"{"verdict":"accept","findings":[],"blocked":"no tools"}"#,
            "no tools",
        ),
        (
            "RESULT",
            r#"{"verdict":"conflict","findings":[],"blocked":null}"#,
            "only a ship",
        ),
    ] {
        let out = r
            .command(why)
            .args(["--pull", "7"])
            .env(key, value)
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(text(&out).1.contains(why), "{:?}", text(&out));
        assert!(!r.home.path().join(why).join("receipt.json").exists());
    }
    assert_eq!(r.read("cm/spend.jsonl").lines().count(), 6);
}

#[test]
fn interrupt_records_usage_and_cleans_the_checkout() {
    let r = Review::new();
    let out = r
        .command("out")
        .args(["--pull", "7"])
        .env("INTERRUPT", "early")
        .output()
        .unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(text(&out).1.contains("interrupted"), "{:?}", text(&out));
    assert!(r.files("out").is_empty());
    assert_eq!(r.json("cm/spend.jsonl")["usage"]["input_tokens"], 20);
    assert!(!std::path::Path::new(r.read("dirs").trim()).exists());
}

#[test]
fn review_traces_the_kit_and_verdict() {
    use common::telemetry::{attribute, collector, named, spans};
    let r = Review::new();
    let otlp = collector();
    let out = r
        .command("out")
        .args(["--pull", "7"])
        .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp.url)
        .env("OTEL_EXPORTER_OTLP_PROTOCOL", "http/json")
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let spans = spans(&otlp, "/v1/traces", "Check the new line.");
    let worker = named(&spans, "cm.worker");
    for (key, value) in [
        ("gen_ai.request.model", "sample"),
        ("cm.effort", "high"),
        ("cm.verdict", "accept"),
    ] {
        assert_eq!(attribute(worker, key)["stringValue"], value);
    }
}

#[test]
fn completed_reviews_survive_spend_git_and_result_errors() {
    let fix = fix();
    for (failure, lane) in [
        ("spend", "review-gpt"),
        ("spend", "other"),
        ("git", "review-gpt"),
        ("result", "other"),
        ("output", "review-gpt"),
    ] {
        let r = Review::new();
        let root = r.home.path();
        let mut cmd = r.command("out");
        if failure == "spend" {
            cmd.env("XDG_STATE_HOME", root.join("brief"));
        }
        let out = cmd
            .args(["--pull", "7", "--lane", lane])
            .env("RESULT", fix.to_string())
            .env("LATE", failure)
            .output()
            .unwrap();
        let (stdout, stderr) = text(&out);
        assert!(!out.status.success() && stdout.is_empty(), "{stderr}");
        assert!(!root.join("out/receipt.json").exists());
        assert!(!std::path::Path::new(r.read("dirs").trim()).exists());
        if failure == "result" {
            assert_eq!(r.read("out/result.json"), "existing\n");
        }
        if failure == "output" {
            assert_eq!(r.read("out"), "occupied\n");
            let line = stderr.lines().find(|s| s.starts_with('{')).unwrap();
            assert_eq!(serde_json::from_str::<Value>(line).unwrap(), fix);
        } else {
            let saved = fs::read_dir(root.join("out"))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .find(|name| name.starts_with("recovered-"))
                .unwrap_or_else(|| panic!("{failure} {lane}: {stderr}"));
            assert!(stderr.contains(&saved));
            assert_eq!(r.json(&format!("out/{saved}")), fix);
        }
    }
}

#[test]
fn a_late_receipt_is_never_replaced() {
    let r = Review::new();
    let out = r
        .command("out")
        .args(["--pull", "7"])
        .env("LATE", "receipt")
        .output()
        .unwrap();
    assert_eq!(r.read("out/receipt.json"), "existing\n");
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(text(&out).1.contains("receipt.json"));
    assert_eq!(r.json("out/result.json")["verdict"], "accept");
    assert_eq!(fs::read_dir(r.home.path().join("out")).unwrap().count(), 2);
    let retry = r.command("out").args(["--pull", "7"]).output().unwrap();
    assert!(!retry.status.success());
    assert_eq!(r.read("out/receipt.json"), "existing\n");
    assert_eq!(r.read("cm/spend.jsonl").lines().count(), 1);
}

/// The stand-in Codex refuses an option given twice, and leaves its answer only where told.
#[test]
fn a_program_that_passes_codex_its_arguments_gets_the_result_options() {
    for start in [
        r#""env", "codex", "exec", "--json""#,
        r#""env", "codex", "exec", "-o", "stale", "--output-schema=earlier""#,
        // Options of the program's own look like Codex's.
        r#""buffered", "-oL", "-", "codex", "exec""#,
    ] {
        let r = Review::new();
        let root = r.home.path();
        let passes_on = r#"test "$1 $2" = "-oL -"; shift 2; exec "$@""#;
        tool(
            &root.join("bin"),
            "buffered",
            &format!("set -eu\n{passes_on}"),
        );
        r.codex_line(&format!(
            r#"[{start}, "{{permissions}}", "{{model}}", "{{effort}}", "-"]"#
        ));
        let mut command = r.command("out");
        command
            .args(["--pull", "7"])
            .env("RESULT", fix().to_string());
        assert_eq!(r.receipt("out", &mut command)["verdict"], "FIX REQUIRED");
        assert_eq!(r.json("out/result.json"), fix(), "{start}");
        let args = r.read("args");
        let end = "--output-last-message .cm/result.json --output-schema .cm/result.schema.json";
        assert!(args.contains(end), "{args}");
        assert!(!args.contains("stale") && !args.contains("earlier"));
    }
}

/// cm can't see the options a script gives Codex, so it adds none and reads Codex's events.
#[test]
fn a_script_around_codex_gets_the_permissions_and_keeps_its_result_options() {
    for (options, prose) in [("--json -o .cm/last.txt", false), ("--json", true)] {
        let r = Review::new();
        let codex = r.home.path().join("bin/codex");
        r.codex_line(&format!(
            r#"["sh", "-c", 'm=$1 e=$2; shift 2; "$0" exec "$m" "$e" {options} "$@"', "{}", "{{model}}", "{{effort}}", "{{permissions}}"]"#,
            codex.display()
        ));
        let mut command = r.command("out");
        command.args(["--pull", "7"]);
        if prose {
            let out = command.env("RESULT", "Looks wrong.").output().unwrap();
            assert!(!out.status.success());
            let files = r.files("out");
            assert_eq!(files.len(), 1, "{:?}", text(&out));
            assert_eq!(r.read(&format!("out/{}", files[0])), "Looks wrong.");
        } else {
            command.env("RESULT", fix().to_string());
            assert_eq!(r.receipt("out", &mut command)["verdict"], "FIX REQUIRED");
            assert_eq!(r.json("out/result.json"), fix());
        }
        let args = r.read("args");
        let start = format!("exec sample high {options} --ignore-user-config --strict-config -s");
        assert!(args.starts_with(&start), "{args}");
        assert!(!args.contains("--output-"), "{args}");
        assert!(r.read("rules").contains("prefix_rule("));
    }
}

/// A review may build and test, which leaves files behind.
#[test]
fn a_file_git_does_not_track_does_not_spoil_a_review() {
    let r = Review::new();
    let mut command = r.command("out");
    r.receipt("out", command.args(["--pull", "7"]).env("LEAVE", "true"));
}

#[test]
fn owner_settings_apply_to_the_selected_account() {
    let r = Review::new();
    let tomorrow = (time::OffsetDateTime::now_utc() + time::Duration::days(1)).date();
    let settings = r.home.path().join("cm/settings.toml");
    fs::write(
        &settings,
        format!(
            r#"
gauge_override = [{{account="codex", used=30, until="{tomorrow}T23:59:00Z"}}]
push_through = [{{account="claude:test", until="2099-01-01T00:00:00Z"}}]
{}"#,
            r.read("cm/settings.toml")
        ),
    )
    .unwrap();
    let out = r
        .command("override")
        .args(["--pull", "7"])
        .env("USED", "null")
        .output()
        .unwrap();
    assert!(
        out.status.success() && text(&out).1.contains("gauge override"),
        "{:?}",
        text(&out)
    );
    let out = r
        .command("through")
        .args(["--pull", "7", "--lane", "other"])
        .env("USED", "91")
        .output()
        .unwrap();
    assert!(
        out.status.success() && text(&out).1.contains("push_through"),
        "{:?}",
        text(&out)
    );
    assert_eq!(r.read("gauges").lines().count(), 3);
}

#[test]
fn reserves_require_an_explicit_settings_file() {
    let r = Review::new();
    let settings = r.home.path().join("cm/settings.toml");
    fs::write(
        &settings,
        format!(
            "{}\n[reserve]\ncodex = {{ weekly = 0 }}\n",
            r.read("cm/settings.toml")
        ),
    )
    .unwrap();
    let review = |out| {
        let mut cmd = r.command(out);
        cmd.args(["--pull", "7"]).env("USED", "95");
        cmd
    };
    let out = review("held").output().unwrap();
    assert!(!out.status.success());
    assert!(text(&out).1.contains("ceiling 95%"), "{:?}", text(&out));
    let out = review("started")
        .arg("--settings")
        .arg(&settings)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
}

#[test]
fn an_answer_is_saved_when_the_run_then_fails_or_is_interrupted() {
    let conflict =
        json!({"verdict":"conflict","findings":[{"row":"new","text":"kept"}],"blocked":null});
    std::thread::scope(|scope| {
        for lane in ["review-gpt", "other"] {
            for (key, value, answer, why) in [
                ("EXIT", "1", fix(), "harness ended with exit status: 1"),
                ("INTERRUPT", "late", fix(), "harness interrupted"),
                ("EXIT", "0", conflict.clone(), "only a ship gate"),
            ] {
                scope.spawn(move || {
                    let r = Review::new();
                    let out = r
                        .command("out")
                        .args(["--pull", "7", "--lane", lane])
                        .env("RESULT", answer.to_string())
                        .env(key, value)
                        .output()
                        .unwrap();
                    let (stdout, stderr) = text(&out);
                    assert!(!out.status.success() && stdout.is_empty(), "{stderr}");
                    assert!(stderr.contains(why), "{lane}: {stderr}");
                    let files = r.files("out");
                    let [saved] = &files[..] else {
                        panic!("{lane} {why}: {files:?}")
                    };
                    assert!(saved.starts_with("recovered-") && saved.ends_with(".json"));
                    assert!(stderr.contains(saved), "{stderr}");
                    assert_eq!(r.json(&format!("out/{saved}")), answer);
                    assert_eq!(r.read("cm/spend.jsonl").lines().count(), 1);
                });
            }
        }
    });
}

#[test]
fn an_answer_that_is_not_the_expected_json_is_saved_as_text() {
    let prose = "Looks wrong.\n```json\n{\"verdict\": \"fix\"}\n```";
    let clean = ("EXIT", "0", "review: invalid review result");
    let failed = ("EXIT", "1", "harness ended with exit status: 1");
    let stopped = ("INTERRUPT", "late", "harness interrupted");
    std::thread::scope(|scope| {
        for (lane, last, (key, value, why)) in [
            ("review-gpt", None, clean),
            ("review-gpt", None, failed),
            ("review-gpt", None, stopped),
            ("other", None, clean),
            ("other", None, failed),
            ("other", None, stopped),
            // A wrapper that drops cm's format prints the reply itself.
            ("other", Some("Looks wrong."), clean),
            ("other", Some(r#"{"verdict":"fix"}"#), failed),
        ] {
            scope.spawn(move || {
                let r = Review::new();
                let out = r
                    .command("out")
                    .args(["--pull", "7", "--lane", lane])
                    .env("RESULT", prose)
                    .env("LAST", last.unwrap_or_default())
                    .env(key, value)
                    .output()
                    .unwrap();
                let (stdout, stderr) = text(&out);
                assert!(!out.status.success() && stdout.is_empty(), "{stderr}");
                let files = r.files("out");
                let [saved] = &files[..] else {
                    panic!("{lane} {why}: {files:?} {stderr}")
                };
                assert!(saved.starts_with("recovered-") && saved.ends_with(".txt"));
                let error = stderr.lines().find(|line| line.contains(why)).unwrap();
                assert!(error.contains(saved), "{stderr}");
                let text = r.read(&format!("out/{saved}"));
                assert_eq!(text.trim_end(), last.unwrap_or(prose));
            });
        }
    });
}

#[test]
fn a_run_without_an_answer_saves_nothing() {
    let failed = ("EXIT", "1", "harness ended with exit status: 1");
    let stopped = ("INTERRUPT", "late", "harness interrupted");
    let login = r#"{"type":"result","is_error":true,"result":"Please run /login"}"#;
    std::thread::scope(|scope| {
        for (lane, result, last, (key, value, why)) in [
            ("review-gpt", "none", "", failed),
            ("review-gpt", "none", "", stopped),
            ("review-gpt", "", "", failed),
            ("review-gpt", "", "", ("EXIT", "0", "invalid review result")),
            ("other", "", "", failed),
            ("other", "", login, failed),
            (
                "other",
                "",
                login,
                ("EXIT", "0", "review blocked: Please run /login"),
            ),
            ("other", "", r#"{"type":"assistant","message":{}}"#, stopped),
            (
                "other",
                "",
                r#"{"type":"assistant","message":{"content":"par"#,
                stopped,
            ),
        ] {
            scope.spawn(move || {
                let r = Review::new();
                let out = r
                    .command("out")
                    .args(["--pull", "7", "--lane", lane])
                    .env("RESULT", result)
                    .env("LAST", last)
                    .env(key, value)
                    .output()
                    .unwrap();
                let (stdout, stderr) = text(&out);
                assert!(!out.status.success() && stdout.is_empty(), "{stderr}");
                assert!(stderr.contains(why), "{lane} {last}: {stderr}");
                assert!(!stderr.contains("recovered-"), "{stderr}");
                assert!(r.files("out").is_empty(), "{lane} {last}: {stderr}");
            });
        }
    });
}

#[test]
fn a_claude_review_never_prints_text() {
    for options in [
        r#""--output-format", "text""#,
        r#""--output-format=text""#,
        r#""--output-format", "text", "--verbose""#,
        r#""--verbose", "--output-format=json""#,
    ] {
        let r = Review::new();
        r.claude_options(options);
        let receipt = r.success("out", &["--pull", "7", "--lane", "other"]);
        assert_eq!(receipt["spend"]["cost_usd"], 0.25);
        let args = r.read("args");
        assert_eq!(args.matches("--output-format").count(), 1, "{args}");
        assert!(args.contains("--output-format json"), "{args}");
        assert!(!args.contains("--verbose"), "{args}");
    }
}

#[test]
fn a_claude_review_keeps_a_verbose_stream() {
    let r = Review::new();
    r.claude_options(r#""--output-format", "stream-json", "--verbose""#);
    let receipt = r.success("out", &["--pull", "7", "--lane", "other"]);
    assert_eq!(receipt["spend"]["cost_usd"], 0.25);
    let args = r.read("args");
    assert!(
        args.contains("--output-format stream-json --verbose"),
        "{args}"
    );
    assert_eq!(args.matches("--output-format").count(), 1, "{args}");
}

#[test]
fn text_that_cannot_be_saved_is_printed() {
    let r = Review::new();
    let out = r
        .command("out")
        .args(["--pull", "7"])
        .env("RESULT", "Looks wrong.")
        .env("LATE", "output")
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    assert!(!out.status.success() && stdout.is_empty(), "{stderr}");
    assert_eq!(r.read("out"), "occupied\n");
    assert!(stderr.contains("could not save"), "{stderr}");
    assert!(stderr.lines().any(|line| line == "Looks wrong."));
    assert!(stderr.contains("review: invalid review result"), "{stderr}");
}

#[test]
fn a_review_runs_on_the_second_listed_account_while_the_first_is_held() {
    let r = Review::new();
    let root = r.home.path();
    fs::create_dir(root.join(".claude-spent")).unwrap();
    let settings = r
        .read("cm/settings.toml")
        .replace("profiles = [\"test\"]", "profiles = [\"spent\", \"test\"]");
    fs::write(root.join("cm/settings.toml"), settings).unwrap();
    tool(
        &root.join("bin"),
        "codexbar",
        r#"
case "$CLAUDE_CONFIG_DIR" in
    */.claude-spent) used=90 ;;
    *) used=$USED ;;
esac
printf '[{"usage":{"secondary":{"usedPercent":%s}}}]\n' "$used"
"#,
    );
    let review = |out, used| {
        r.command(out)
            .args(["--pull", "7", "--lane", "other"])
            .env("USED", used)
            .output()
            .unwrap()
    };
    let out = review("held", "95");
    let err = text(&out).1;
    assert!(!out.status.success(), "{err}");
    for said in [
        "claude:spent held (90% weekly",
        "claude:test held (95% weekly",
    ] {
        assert!(err.contains(said), "{said}: {err}");
    }
    assert!(!root.join("dirs").exists());

    // The stand-in reviewer refuses any profile but the second.
    let out = review("second", "89");
    let err = text(&out).1;
    assert!(out.status.success(), "{err}");
    assert!(err.contains("cm review: claude:test may start"), "{err}");
}

#[test]
fn signed_out_review_stops_before_checkout() {
    let r = Review::new();
    let bin = r.home.path().join("bin");
    tool(&bin, "codexbar", "exit 1");
    tool(&bin, "claude", r#"echo '{"loggedIn":false}'"#);
    let out = r
        .command("held")
        .args(["--pull", "7", "--lane", "other"])
        .output()
        .unwrap();
    let err = text(&out).1;
    assert!(
        !out.status.success()
            && err.contains("signed out")
            && err.contains("CLAUDE_CONFIG_DIR=~/.claude-test claude auth login"),
        "{err}"
    );
    assert!(!r.home.path().join("dirs").exists());
}
