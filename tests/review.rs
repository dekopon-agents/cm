//! Standalone reviews need a model kit and a gauge, but no claim, API or work token.

#![allow(clippy::disallowed_methods)]
mod common;

use std::fs;
use std::process::Command;

use common::{RunStore, StandIn, cm_command, commit, problem, repository, sh, text, token, tool};
use serde_json::{Value, json};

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
        for (lane, harness) in [("review-gpt", "codex-exec"), ("other", "claude-print")] {
            table.push_str(&format!(r#"
[[lanes]]
worker = "model"
kit = {{ harness = "{harness}", model = "sample", effort = "high", recipe = {{ template = "review", rules = [], skills = [] }} }}
limits = {{ capacity = 1, lease = 3600, attempts = 3 }}
lane = {{ name = "{lane}", asks = 2, preflight = false, after = [], adopts = false }}
"#));
        }
        fs::write(config.join("lanes.toml"), table).unwrap();
        fs::write(config.join("settings.toml"), format!(r#"
[repositories]
"O/R" = {:?}
[harnesses]
codex-exec = ["codex", "exec", "-o", "stale", "--sandbox=workspace-write", "--dangerously-bypass-approvals-and-sandbox", "{{model}}", "{{effort}}", "-"]
claude-print = ["claude", "-p", "--dangerously-skip-permissions", "{{model}}", "{{effort}}"]
[lanes.other]
profile = "test"
[prices.sample]
input = 1.0
cached_input = 0.5
cache_write = 1.5
output = 2.0
"#, root.join("origin.git"))).unwrap();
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
test "$(git rev-parse HEAD)" = "$HEAD"
test ! -e later
test ! -e .cm/claim.json
test -s .cm/result.schema.json
pwd >> "$HOME/dirs"
echo "$*" > "$HOME/args"
cat > "$HOME/packet"
case "${LATE:-}" in
    result|receipt) echo existing > "$HOME/out/$LATE.json" ;;
    git) mv .git .git-away ;;
    output) mv "$HOME/out" "$HOME/moved"; echo occupied > "$HOME/out" ;;
esac
case "$0" in
    *claude)
        test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-test"
        echo '{"type":"result","session_id":"session-a","result":"{\"verdict\":\"fix\",\"findings\":[{\"row\":\"new\",\"text\":\"missing test\"}],\"blocked\":null}","usage":{"input_tokens":10,"cache_creation_input_tokens":2,"cache_read_input_tokens":1,"output_tokens":3},"total_cost_usd":0.25}'
        ;;
    *)
        echo '{"type":"thread.started","thread_id":"sample-thread"}'
        echo '{"type":"turn.completed","usage":{"input_tokens":20,"cached_input_tokens":4,"output_tokens":10}}'
        if [ -n "${INTERRUPT:-}" ]; then kill -INT "$PPID"; sleep 10; fi
        printf '%s\n' "$RESULT" > .cm/result.json
        if [ -n "${EDIT:-}" ]; then echo edited >> a; fi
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

    fn success(&self, folder: &str, args: &[&str]) -> Value {
        self.successful(self.command(folder), folder, args)
    }

    fn successful(&self, mut command: Command, folder: &str, args: &[&str]) -> Value {
        let out = command.args(args).output().unwrap();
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
        assert_eq!(last["model"], "sample");
        assert_eq!(last["effort"], "high");
        assert!(self.read("args").contains("sample high"));
        assert!(!self.read("args").contains("dangerously"));
        receipt
    }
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
        "--sandbox read-only",
        "--json",
        "--output-schema .cm/result.schema.json",
        "--output-last-message .cm/result.json",
    ] {
        assert!(r.read("args").contains(arg));
    }
    for part in [
        "Check the new line.",
        "diff --git a/a",
        "+new line",
        "     2\tnew line",
    ] {
        assert!(r.read("packet").contains(part), "{part}");
    }
    let pull = r.success(
        "pr",
        &[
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
        ],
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
    assert!(r.read("args").contains("--tools Read,Grep,Glob"));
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
    let sent = r.successful(with_api(r.command("sent")), "sent", &args);
    let kept = r.successful(with_api(r.command("kept")), "kept", &args);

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
        ("EDIT", "true", "changed HEAD"),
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
        .env("INTERRUPT", "1")
        .output()
        .unwrap();
    assert!(!out.status.success() && out.stdout.is_empty());
    assert!(text(&out).1.contains("interrupted"), "{:?}", text(&out));
    assert!(!r.home.path().join("out/receipt.json").exists());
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
    let fix =
        json!({"verdict":"fix","findings":[{"row":"new","text":"missing test"}],"blocked":null});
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

#[test]
fn wrapped_codex_gets_the_review_result_paths() {
    let r = Review::new();
    let path = r.home.path().join("cm/settings.toml");
    fs::write(
        path,
        r.read("cm/settings.toml").replace(
            r#"["codex", "exec""#,
            r#"["env", "codex", "exec", "--output-schema=old""#,
        ),
    )
    .unwrap();
    r.success("wrapped", &["--pull", "7"]);
    let args = r.read("args");
    assert!(
        args.contains("--output-schema .cm/result.schema.json"),
        "{args}"
    );
    assert!(args.contains("--output-last-message .cm/result.json"));
    assert!(!args.contains("stale") && !args.contains("old"));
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
fn a_review_runs_on_the_second_listed_account_while_the_first_is_held() {
    let r = Review::new();
    let root = r.home.path();
    fs::create_dir(root.join(".claude-spent")).unwrap();
    let settings = r
        .read("cm/settings.toml")
        .replace("profile = \"test\"", "profiles = [\"spent\", \"test\"]");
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
