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
        "packet": format!("Introduction.\n\n{rule}\n\n- Other instructions.\nCard: sort the books.\nLease: return by noon.\n")
    }]})
}

fn row<'a>(lanes: &'a [Value], name: &str) -> Option<&'a Value> {
    lanes.iter().find(|row| row["lane"]["name"] == name)
}

fn helper_preview(body: &Value, rule: &str) -> (u16, String) {
    let lanes = body["lanes"].as_array().unwrap();
    if lanes
        .iter()
        .any(|r| r["lane"]["asks"].as_u64().unwrap() == 0)
    {
        return (422, problem("bad_lanes", "Asks must be positive."));
    }
    for name in ["disputes", "mac"] {
        if row(lanes, name).is_none_or(|r| r["worker"] != "person") {
            return (422, problem("bad_lanes", "Missing required person lane."));
        }
    }
    let template = body["drafts"][0]["file"]["text"].as_str().unwrap();
    for slot in ["{{card}}", "{{lease}}"] {
        if !template.contains(slot) {
            return (422, problem("bad_template", &format!("Missing {slot}.")));
        }
    }
    (200, preview(rule).to_string())
}

fn check_agents(output: &str, expected: &str) {
    let agents: Value = serde_json::from_str(output).unwrap();
    assert_eq!(agents.as_object().unwrap().len(), 1);
    let agent = &agents["helper"];
    assert_eq!(agent["prompt"], expected);
    assert!(!agent["description"].as_str().unwrap().is_empty());
}

#[test]
fn each_launch_reads_the_current_quote_in_all_three_forms() {
    let tokens = tempfile::tempdir().unwrap();
    token(tokens.path(), "sample", "read", None);
    let read = std::fs::read_to_string(tokens.path().join("sample/@read.jwt")).unwrap();
    let api = StandIn::start(|req, n| {
        let rule = if n < 3 {
            QUOTE
        } else {
            "> Revised.\n>\n> Again."
        };
        helper_preview(&req.json(), rule)
    });
    let launch = |flag: Option<&str>| {
        let before = api.requests().len();
        let mut args = vec!["--epoch", "sample", "subagent"];
        args.extend(flag);
        let out = cm(&api.url, tokens.path(), &args);
        assert!(out.status.success(), "{:?}", text(&out));
        assert_eq!(api.requests().len(), before + 1);
        text(&out).0
    };
    for expected in [PROMPT, "Revised.\n\nAgain."] {
        assert_eq!(launch(None), expected);
        let prompt: String = serde_json::from_str(&launch(Some("--json"))).unwrap();
        assert_eq!(prompt, expected);
        check_agents(&launch(Some("--claude")), expected);
    }

    let sent = api.requests();
    assert_eq!(sent.len(), 6);
    for req in sent {
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/epochs/sample/cards/helper/preview");
        assert!(req.header("authorization") == Some(&format!("Bearer {}", read.trim())));
        let body = req.json();
        assert_eq!(body["lane"], "helper");
        let lanes = body["lanes"].as_array().unwrap();
        assert_eq!(lanes.len(), 3);
        let lane = row(lanes, "helper").unwrap();
        assert_eq!(lane["worker"], "model");
        assert_eq!(lane["lane"]["asks"], 1);
        for name in ["disputes", "mac"] {
            let person = row(lanes, name).unwrap();
            assert_eq!(person["worker"], "person");
            assert!(person["lane"]["asks"].as_u64().unwrap() > 0);
            assert_eq!(person.get("kit"), Some(&Value::Null));
            assert!(person.get("limits").is_none());
        }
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
        assert_eq!(
            drafts[0]["file"]["text"],
            "{{rules}}\n{{card}}\n{{lease}}\n"
        );
        let card = body["file"]["text"].as_str().unwrap();
        assert!(card.contains("cmrn:sample:card/helper"));
        assert!(card.contains("classes = ['change']"));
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
    let api = StandIn::start(|req, _| helper_preview(&req.json(), QUOTE));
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
