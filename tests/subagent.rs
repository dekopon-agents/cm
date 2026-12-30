//! A launcher needs only the read token. No recipe files or saved claims.
#![allow(clippy::disallowed_methods)]

mod common;

use common::*;
use serde_json::{Value, json};

const QUOTE: &str = "> Café \"blue\" & $HOME \\ desk.  \r\n>\r\n>   Indented.\r\n>Last line.";
const PROMPT: &str = "Café \"blue\" & $HOME \\ desk.  \n\n  Indented.\nLast line.";

fn preview(rule: &str) -> Value {
    json!({"claims": [{
        "lane": "helper", "card": "helper", "card_kind": "work", "pins": [],
        "packet": format!("Introduction.\n\n{rule}\n\n- Other instructions.\n")
    }]})
}

fn check_agents(output: &str, expected: &str) {
    let agents: Value = serde_json::from_str(output).unwrap();
    assert_eq!(agents.as_object().unwrap().len(), 1);
    let agent = &agents["helper"];
    assert_eq!(agent["prompt"], expected);
    assert!(!agent["description"].as_str().unwrap().is_empty());
}

#[test]
fn each_launch_reads_the_current_quote_in_both_forms() {
    let tokens = tempfile::tempdir().unwrap();
    token(tokens.path(), "sample", "read", None);
    let api = StandIn::start(|_, n| {
        let rule = if n < 2 { QUOTE } else { "> Revised." };
        (200, preview(rule).to_string())
    });
    for expected in [PROMPT, "Revised."] {
        let mut args = vec!["--epoch", "sample", "subagent"];
        let bare = cm(&api.url, tokens.path(), &args);
        assert!(bare.status.success(), "{:?}", text(&bare));
        assert_eq!(text(&bare).0, expected);
        args.push("--claude");
        let agents = cm(&api.url, tokens.path(), &args);
        assert!(agents.status.success(), "{:?}", text(&agents));
        check_agents(&text(&agents).0, expected);
    }

    let sent = api.requests();
    assert_eq!(sent.len(), 4);
    for req in sent {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/epochs/sample/cards/helper/preview");
        assert!(req.header("authorization").is_some());
        let body = req.json();
        assert_eq!(body["lane"], "helper");
        assert_eq!(body["lanes"].as_array().unwrap().len(), 1);
        let lane = &body["lanes"][0];
        assert_eq!(lane["lane"]["name"], body["lane"]);
        assert_eq!(
            lane["kit"]["recipe"],
            json!({
                "template":"helper", "rules":["worker"], "skills":[]
            })
        );
        let drafts = body["drafts"].as_array().unwrap();
        assert_eq!(drafts.len(), 1);
        assert_eq!(drafts[0]["kind"], "template");
        assert_eq!(drafts[0]["id"], "helper");
        assert_eq!(drafts[0]["file"]["text"], "{{rules}}\n");
        let card = body["file"]["text"].as_str().unwrap();
        assert!(card.contains("cmrn:sample:card/helper"));
        for file in [&body["file"], &drafts[0]["file"]] {
            assert_eq!(file["hash"], sha256(file["text"].as_str().unwrap()));
            assert_eq!(file["commit"].as_str().unwrap().len(), 40);
        }
    }
}

#[test]
fn failures_explain_why_without_printing_a_prompt() {
    let tokens = tempfile::tempdir().unwrap();
    let check = |url: &str, why: &str| {
        for flag in [None, Some("--claude"), Some("--json")] {
            let mut args = vec!["--epoch", "demo", "subagent"];
            args.extend(flag);
            let out = cm(url, tokens.path(), &args);
            let (stdout, stderr) = text(&out);
            assert!(!out.status.success());
            assert_eq!(stdout, "");
            assert!(stderr.contains(why), "{stderr}");
        }
    };
    let api = StandIn::start(|_, _| (409, problem("unaccepted", "No accepted worker rule.")));
    check(&api.url, "demo/@read.jwt");
    assert!(api.requests().is_empty());
    token(tokens.path(), "demo", "read", None);
    check(&api.url, "refused unaccepted: No accepted worker rule.");
    let down = StandIn::start_with::<String>(|_, _| Reply::Stop);
    check(&down.url, "the API did not answer");
}

#[test]
fn a_missing_packet_or_ambiguous_preamble_stops_the_launch() {
    let tokens = tempfile::tempdir().unwrap();
    token(tokens.path(), "demo", "read", None);
    let mut wrong = preview("> Another task.");
    wrong["claims"][0]["card_kind"] = json!("bug");
    let mut missing = preview(QUOTE);
    missing["claims"][0]
        .as_object_mut()
        .unwrap()
        .remove("packet");
    for (reply, reason) in [
        (wrong, "work packet"),
        (missing, "work packet"),
        (preview("No quote."), "one nonempty quote block"),
        (preview(">\n>  "), "one nonempty quote block"),
        (preview("> One.\n\n> Two."), "one nonempty quote block"),
    ] {
        let api = StandIn::start(move |_, _| (200, reply.to_string()));
        let out = cm(
            &api.url,
            tokens.path(),
            &["--epoch", "demo", "subagent", "--claude"],
        );
        let (stdout, stderr) = text(&out);
        assert!(!out.status.success());
        assert_eq!(stdout, "");
        assert!(
            stderr.contains("preamble unavailable") && stderr.contains(reason),
            "{stderr}"
        );
    }
}

#[test]
fn help_launches_pass_one_json_argument_and_one_toml_setting() {
    let help = cm_command().args(["subagent", "--help"]).output().unwrap();
    assert!(help.status.success());
    let dir = tempfile::tempdir().unwrap();
    token(dir.path(), "demo", "read", None);
    let api = StandIn::start(|_, _| (200, preview(QUOTE).to_string()));
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_cm"), dir.path().join("cm")).unwrap();
    let (usage, _) = text(&help);
    for (name, flag) in [("claude", "--agents"), ("codex", "-c")] {
        tool(
            dir.path(),
            name,
            &format!(r#"test "$#" = 2 && test "$1" = "{flag}" && printf '%s' "$2""#),
        );
        let line = usage
            .lines()
            .find(|line| line.contains(&format!(" {name} {flag} ")))
            .unwrap();
        let out = std::process::Command::new("/bin/sh")
            .args(["-c", line])
            .env("PATH", dir.path())
            .env("CM_API", &api.url)
            .env("CM_TOKEN_DIR", dir.path())
            .env_remove("CM_EPOCH")
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", text(&out));
        let arg = text(&out).0;
        if name == "claude" {
            check_agents(&arg, PROMPT);
        } else {
            let config: toml::Table = toml::from_str(&arg).unwrap();
            assert_eq!(config["developer_instructions"].as_str(), Some(PROMPT));
        }
    }
}
