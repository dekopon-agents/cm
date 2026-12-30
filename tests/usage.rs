//! Standalone usage checks against a recording quota API.

#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::process::Command;

use common::{StandIn, cm_command, quota, text, token, tool};
use serde_json::json;

fn gauge(home: &std::path::Path, account: &str, api: &StandIn) -> Command {
    fs::create_dir(home.join(".claude-example")).unwrap();
    fs::create_dir(home.join("cm")).unwrap();
    token(home, "demo", "read", None);
    token(home, "demo", "admit", None);
    api.quota();
    tool(
        home,
        "codexbar",
        r#"set -eu
first=no
if [ ! -s calls ]; then first=yes; fi
echo read >> calls
case "$ACCOUNT" in
    codex)
        test "$*" = 'usage --provider codex --json'
        test -z "${CLAUDE_CONFIG_DIR+x}" ;;
    claude:example)
        test "$*" = 'usage --provider claude --source cli --json'
        test "$CLAUDE_CONFIG_DIR" = "$HOME/.claude-example" ;;
    *) exit 2 ;;
esac
if [ "$first" = yes ] && [ "${FAIL_FIRST:-}" ]; then
    printf 'gauge\noffline\n' >&2
    exit 1
fi
printf '[{"usage":{"secondary":{"usedPercent":%s%s}}}]\n' "$USED" "${RESET:-}"
"#,
    );
    let mut cmd = cm_command();
    cmd.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", home)
        .env("XDG_CONFIG_HOME", home)
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", home)
        .args(["--epoch", "demo"])
        .env("CM_USAGE_CEILING", "100")
        .env("CLAUDE_CONFIG_DIR", "inherited")
        .env("ACCOUNT", account)
        .args(["usage", account]);
    cmd
}

fn check(cmd: &mut Command, success: bool, reads: usize) -> String {
    let calls = cmd.get_current_dir().unwrap().join("calls");
    fs::write(&calls, "").unwrap();
    let out = cmd.output().unwrap();
    let (stdout, stderr) = text(&out);
    let line = format!("{stdout}{stderr}");
    assert_eq!(
        out.status.code(),
        Some(if success { 0 } else { 1 }),
        "{line}"
    );
    assert_eq!(line.lines().count(), 1, "{line}");
    assert_eq!(
        fs::read_to_string(calls).unwrap().lines().count(),
        reads,
        "{line}"
    );
    line
}

#[test]
fn usage_asks_only_for_the_named_account_with_read_and_admit() {
    for name in ["codex", "claude:example"] {
        let home = tempfile::tempdir().unwrap();
        let api = StandIn::start::<String>(|r, _| panic!("unexpected {}", r.path));
        let mut cmd = gauge(home.path(), name, &api);
        let allowed = check(
            cmd.env("USED", "5.5")
                .env("FAIL_FIRST", "yes")
                .env("RESET", r#","resetsAt":"2099-01-01T00:00:00Z""#),
            true,
            2,
        );
        assert!(allowed.contains("room for one job"));
        let held = check(cmd.env_remove("FAIL_FIRST").env("USED", "100"), false, 1);
        assert!(held.contains("100% weekly"), "{held}");
        let unread = check(cmd.env("USED", "null"), false, 2);
        assert!(unread.contains("weekly gauge unread"), "{unread}");
        let requests = api.requests();
        assert_eq!(requests.len(), 6);
        for pair in requests.chunks(2) {
            assert_eq!(pair[0].path, "/v1/quota/accounts");
            assert_eq!(pair[1].path, "/v1/epochs/demo/quota/admit");
            for req in pair {
                quota::assert_scope(
                    req,
                    if req.method == "POST" {
                        "admit"
                    } else {
                        "read"
                    },
                );
            }
            let body = pair[1].json();
            assert_eq!(body["logins"].as_array().unwrap().len(), 1);
            assert_eq!(body["logins"][0]["account"], name);
            assert_eq!(
                body["provider"],
                if name == "codex" {
                    "openai-chatgpt-subscription"
                } else {
                    "anthropic-subscription"
                }
            );
        }
        assert_eq!(
            requests[1].json()["logins"][0]["reading"]["windows"],
            json!([{"used_percent":5.5,"window":"weekly","resets_at":4070908800_u64}])
        );
        assert!(requests[5].json()["logins"][0].get("reading").is_none());
    }
}

#[test]
fn signed_out_usage_gives_the_login_command_and_omits_the_reading() {
    let home = tempfile::tempdir().unwrap();
    let api = StandIn::start::<String>(|_, _| unreachable!());
    let mut cmd = gauge(home.path(), "codex", &api);
    tool(home.path(), "codex", "echo 'Not logged in' >&2; exit 1");
    let out = cmd.env("USED", "1").output().unwrap();
    assert!(!out.status.success());
    assert!(
        text(&out).1.contains("codex login --device-auth"),
        "{:?}",
        text(&out)
    );
    assert_eq!(
        api.admissions()[0].json()["logins"][0],
        json!({"account":"codex","signed_out":true})
    );
}

#[test]
fn retired_settings_give_only_supported_commands_alone_and_together() {
    let home = tempfile::tempdir().unwrap();
    let api = StandIn::start::<String>(|_, _| unreachable!());
    let mut cmd = gauge(home.path(), "codex", &api);
    cmd.args(["--settings", "cm/settings.toml"]);
    let settings = [
        (
            "push_through=[{account='codex',until='2099-02-01T03:04:05-05:00'}]",
            vec![
                "Delete `push_through`",
                "cm quota set codex --past-full --until 2099-02-01T03:04:05-05:00 --reason",
                "can spend money",
                "requires the owner's word for that login",
            ],
        ),
        (
            "gauge_override=[{account='codex',used=16}]",
            vec![
                "Delete `gauge_override`",
                "usage percentage has no replacement",
            ],
        ),
        (
            "[reserve]\n'claude:blue'={five_hour=10.5,weekly=7}",
            vec![
                "Delete [reserve]",
                "cm quota set claude:blue --reserve five-hour=10.5 --reserve weekly=7 --reason",
            ],
        ),
        (
            "[run]\nprofiles=['blue','red']",
            vec![
                "Delete `profiles` under [run]",
                "provider-wide",
                "cm quota set claude:blue --first --reason",
            ],
        ),
    ];
    let run = |cmd: &mut Command, body: &str| {
        fs::write(home.path().join("cm/settings.toml"), body).unwrap();
        let out = cmd.output().unwrap();
        assert!(!out.status.success());
        text(&out).1
    };
    for (body, expected) in &settings {
        let err = run(&mut cmd, body);
        for phrase in expected {
            assert!(err.contains(phrase), "{phrase}: {err}");
        }
        if body.starts_with("gauge_override") {
            assert!(!err.contains("cm quota set"));
        }
    }
    let body = settings
        .iter()
        .map(|(s, _)| *s)
        .collect::<Vec<_>>()
        .join("\n");
    let err = run(
        &mut cmd,
        &format!(
            "{body}\n[lanes.review]\nprofiles=['red','blue']\n[adjudicate.epochs.demo]\nharness='claude-print'\nmodel='claude-demo'\neffort='low'\nprofiles=['blue']"
        ),
    );
    for phrase in [
        "Delete `profiles` under [lanes.review]",
        "Delete `profiles` under [adjudicate.epochs.demo]",
        "Conflicting lists cannot be reproduced",
        "Delete `gauge_override`",
        "Delete [reserve]",
        "Delete `push_through`",
    ] {
        assert!(err.contains(phrase), "{phrase}: {err}");
    }
    assert!(!err.contains("--first") && !err.contains("--last"));
    assert!(api.requests().is_empty());
}

#[test]
fn the_api_can_use_shared_evidence_but_cannot_redirect_a_named_check() {
    let home = tempfile::tempdir().unwrap();
    let api = StandIn::start::<String>(|_, _| unreachable!());
    let mut cmd = gauge(home.path(), "claude:example", &api);
    api.on_quota(|req, n| {
        if req.method == "GET" {
            return (200, quota::accounts(&["claude:other", "claude:example"]));
        }
        let name = if n == 0 {
            "claude:example"
        } else {
            "claude:other"
        };
        let reply = json!({"permission":"start","account":name,"candidates":[{
            "account":name,"permission":"start","reason":"recent shared reading"
        }]});
        (200, reply.to_string())
    });
    let line = check(cmd.env("USED", "null"), true, 2);
    assert!(
        line.contains("claude:example may start (recent shared reading)"),
        "{line}"
    );
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    assert!(text(&out).1.contains("available local login"));
    for req in api.admissions() {
        assert_eq!(
            req.json()["logins"],
            json!([{"account":"claude:example","signed_out":false}])
        );
    }
}

#[test]
fn usage_reads_only_the_selected_loops_records_without_consuming_them() {
    use std::time::{Duration, SystemTime};

    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let api = StandIn::start::<String>(|_, _| unreachable!());
    let mut cmd = gauge(root, "codex", &api);
    let settings = root.join("cm/settings.toml");
    let key = common::sha256(&format!("{}\0{}", api.url, settings.display()));
    let dir = root.join("state/cm/demo/refusals").join(key);
    fs::create_dir_all(&dir).unwrap();
    cmd.env("XDG_STATE_HOME", root.join("state"));
    let file = dir.join("earlier.json");
    let notice = dir.join("earlier.commands");
    fs::write(&notice, r#""for the loop""#).unwrap();
    for (age, used, held) in [(300, "1", true), (1801, "100", true), (1801, "1", false)] {
        let at = SystemTime::now() - Duration::from_secs(age);
        let record =
            json!({"account":"codex","at":at,"used_tokens":false,"hold":"Retry"}).to_string();
        fs::write(&file, &record).unwrap();
        check(cmd.env("USED", used), !held, 1);
        let login = &api.admissions().last().unwrap().json()["logins"][0];
        assert_eq!(login["refused_at"].is_number(), held, "{login}");
        assert_eq!(fs::read_to_string(&file).unwrap(), record);
    }
    let saved = r#"{"notices":{"codex":"SignedOut"}}"#;
    fs::write(dir.join("logins"), saved).unwrap();
    let out = cmd.output().unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(
        api.admissions().last().unwrap().json()["logins"][0],
        json!({"account":"codex","signed_out":true})
    );
    tool(
        root,
        "codex",
        r#"test "$*" = "login status" && echo 'Logged in' >&2"#,
    );
    check(&mut cmd, true, 1);
    let login = &api.admissions().last().unwrap().json()["logins"][0];
    assert_eq!(login["signed_out"], false);
    assert!(login["reading"].is_object(), "{login}");
    assert_eq!(fs::read_to_string(dir.join("logins")).unwrap(), saved);
    fs::write(root.join("other.toml"), "").unwrap();
    tool(root, "codex", "exit 2");
    check(cmd.args(["--settings", "other.toml"]), true, 1);
    assert!(notice.is_file());
}

#[test]
fn confirmed_login_clears_only_worker_sign_outs_seen_before_the_probe() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let api = StandIn::start::<String>(|_, _| unreachable!());
    let mut cmd = gauge(root, "codex", &api);
    let settings = root.join("cm/settings.toml");
    let key = common::sha256(&format!("{}\0{}", api.url, settings.display()));
    let state = root.join("state/cm/demo");
    let dir = state.join("refusals").join(key);
    fs::create_dir_all(&dir).unwrap();
    cmd.env("XDG_STATE_HOME", root.join("state"))
        .env("USED", "2");
    let file = dir.join("earlier.json");
    let record = json!({
        "account":"codex", "at":std::time::UNIX_EPOCH, "used_tokens":false, "hold":"SignedOut"
    })
    .to_string();
    fs::write(&file, &record).unwrap();
    tool(root, "codex", "echo 'Logged in' >&2");
    check(&mut cmd, true, 1);
    assert_eq!(fs::read_to_string(&file).unwrap(), record);

    // Another refusal for the same login arrives while admission is in flight.
    quota::refuse_during_admit(&api, &state, &settings, "SignedOut");
    let line = check(&mut cmd, false, 1);
    assert!(line.contains("signed out during setup"), "{line}");
    for request in api.admissions() {
        let login = &request.json()["logins"][0];
        assert_eq!(login["signed_out"], false);
        assert!(login["reading"].is_object(), "{login}");
    }

    // A report appearing during the probe must already reach the API.
    tool(
        root,
        "codex",
        r#"printf '%s' "$RECORD" > "$REPORT"
echo 'Logged in' >&2"#,
    );
    let out = cmd
        .env("RECORD", record)
        .env("REPORT", dir.join("another.json"))
        .output()
        .unwrap();
    assert!(!out.status.success(), "{:?}", text(&out));
    assert_eq!(
        api.admissions().last().unwrap().json()["logins"][0],
        json!({"account":"codex","signed_out":true})
    );
}

#[test]
fn a_reader_alone_cannot_request_quota_admission() {
    let home = tempfile::tempdir().unwrap();
    let api = StandIn::start::<String>(|r, _| panic!("unexpected {}", r.path));
    let mut cmd = gauge(home.path(), "codex", &api);
    fs::remove_file(home.path().join("demo/@admit.jwt")).unwrap();
    let line = check(cmd.env("USED", "5"), false, 1);
    assert!(
        line.contains("@admit.jwt") && line.contains("--template quota:admit:epoch"),
        "{line}"
    );
    assert!(api.admissions().is_empty());
}
