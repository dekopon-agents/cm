//! Exercise minting and use through separate processes. No signing key at read time.
#![allow(clippy::disallowed_methods)]
mod common;

use common::*;
use serde_json::{Value, json};
use std::fs;

const OFFLINE: &str = "http://127.0.0.1:1";

#[test]
fn templates_are_the_document_and_a_local_board_reader_needs_no_key() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let out = cm(OFFLINE, root, &["--json", "token", "templates"]);
    let shown: Value = serde_json::from_slice(&out.stdout).unwrap();
    for key in ["templates", "scopes"] {
        assert_eq!(shown[key], grants()[key]);
    }
    let file = root.join("local.toml");
    fs::write(&file, "[templates]\ntiny = ['board:read:all']").unwrap();
    token(root, "demo", "read", None);
    let key = root.join("signing.pem");
    let out = cm(
        OFFLINE,
        root,
        &[
            "--epoch",
            "demo",
            "token",
            "mint",
            "--key",
            key.to_str().unwrap(),
            "--templates",
            file.to_str().unwrap(),
            "--template",
            "tiny",
            "--slot",
            "read",
            "--for",
            "1h",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    let jwt = fs::read_to_string(root.join("demo/@read.jwt")).unwrap();
    assert!(!text(&out).0.contains(&jwt) && !text(&out).1.contains(&jwt));
    fs::remove_file(key).unwrap();
    let api = StandIn::start(|_, _| (200, empty_board()));
    let out = cm(&api.url, root, &["--epoch", "demo", "board"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let claims = api.requests()[0].claims();
    assert_eq!(
        claims,
        json!({"sub":"read","scopes":["board:read:all"],"exp":claims["exp"]})
    );
}

#[test]
fn a_person_can_read_demand_and_a_same_named_worker_keeps_its_own_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    token(root, "demo", "work", Some("run"));
    let lane = fs::read(root.join("demo/run.jwt")).unwrap();
    let api = StandIn::start(|_, _| (200, r#"{"lanes":[]}"#));
    for (first, expected) in [
        ("demand:read:epoch", json!(["demand:read:epoch"])),
        ("loop", scopes("run")),
    ] {
        let out = cm(
            OFFLINE,
            root,
            &[
                "--epoch",
                "demo",
                "token",
                "mint",
                "--key",
                root.join("signing.pem").to_str().unwrap(),
                "--template",
                first,
                "--template",
                "demand:read:epoch",
                "--slot",
                "run",
                "--sub",
                "sky",
                "--for",
                "1h",
            ],
        );
        assert!(out.status.success(), "{:?}", text(&out));
        let out = cm(&api.url, root, &["--epoch", "demo", "demand"]);
        assert!(out.status.success(), "{:?}", text(&out));
        let claims = api.requests().last().unwrap().claims();
        assert_eq!(
            claims,
            json!({"sub":"sky","scopes":expected,"epoch":"demo","exp":claims["exp"]})
        );
        assert!(fs::read(root.join("demo/run.jwt")).unwrap() == lane);
    }
}

#[test]
fn invalid_definitions_and_mixed_or_unbound_choices_produce_no_token() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let key = root.join("signing.pem");
    let name = key.to_str().unwrap();
    assert!(
        cm(OFFLINE, root, &["key", "new", "--out", name])
            .status
            .success()
    );
    let file = root.join("bad.toml");
    let bad = file.to_str().unwrap();
    let refuse = |extra: &[&str], causes: &[&str]| {
        let mut args = vec![
            "--epoch", "demo", "token", "mint", "--key", name, "--for", "1h",
        ];
        args.extend(extra);
        let out = cm(OFFLINE, root, &args);
        assert!(
            !out.status.success() && out.stdout.is_empty(),
            "{:?}",
            text(&out)
        );
        assert!(!root.join("demo").exists());
        for cause in causes {
            assert!(text(&out).1.contains(cause), "{:?}", text(&out));
        }
    };
    let local = ["--template", "reader", "--templates", bad];
    refuse(&local, &["bad.toml"]);
    for contents in ["", "[templates]", "templates = []"] {
        fs::write(&file, contents).unwrap();
        refuse(&local, &["[templates]"]);
    }
    fs::write(
        &file,
        "typo=1\n[templates]\nreader=[]\nbad='no'\nmixed=[42,'invented','mcp:use','mcp:use']\n",
    )
    .unwrap();
    refuse(
        &local,
        &[
            "typo",
            "shadow",
            "empty scope list",
            "expected an array",
            "expected a scope string",
            "unknown scope",
            "duplicate scope",
        ],
    );
    refuse(&["--template", "bogus"], &["bogus"]);
    refuse(
        &["--template", "builder", "--slot", "read"],
        &["require --lane"],
    );
    refuse(
        &["--template", "reader", "--lane", "sky"],
        &["do not take --lane"],
    );
    refuse(&["--scope", "read"], &["--scope"]);
    refuse(&["--template", "reader", "--scope", "read"], &["--scope"]);
    refuse(&["--template", "reader", "--sub", " "], &["nonempty --sub"]);
}

#[test]
fn renewal_skips_human_session_and_one_off_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for slot in ["plan", "admin", "adjudicate", "label", "operate", "admit"] {
        token_for(root, "demo", slot, None, "-1h");
    }
    token_for(root, "demo", "work", Some("absent"), "-1h");
    let before: Vec<_> = fs::read_dir(root.join("demo"))
        .unwrap()
        .map(|e| {
            let path = e.unwrap().path();
            let old = fs::read(&path).unwrap();
            (path, old)
        })
        .collect();
    let key = root.join("signing.pem");
    let mut args = vec![
        "--epoch",
        "demo",
        "--json",
        "token",
        "renew",
        "--key",
        key.to_str().unwrap(),
    ];
    let out = cm(OFFLINE, root, &args);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({"renewed":[]})
    );
    args.extend(["--within", "7h"]);
    let out = cm(OFFLINE, root, &args);
    assert!(!out.status.success() && text(&out).1.contains("between 0s and 6h"));
    for (path, old) in before {
        assert!(fs::read(path).unwrap() == old);
    }
}

#[test]
fn manual_starts_on_run_default_to_a_distinct_actor_and_allow_an_override() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    token(root, "demo", "work", Some("run"));
    let api = StandIn::start(|req, _| {
        if req.path.ends_with("/starts") {
            (
                200,
                json!({"launch":req.json()["launch"],"lane":"run"}).to_string(),
            )
        } else {
            (409, problem("nothing_claimable", "nothing"))
        }
    });
    for actor in ["lane-run", "sky"] {
        if actor == "sky" {
            let out = cm(
                OFFLINE,
                root,
                &[
                    "--epoch",
                    "demo",
                    "token",
                    "mint",
                    "--key",
                    root.join("signing.pem").to_str().unwrap(),
                    "--template",
                    "builder",
                    "--lane",
                    "run",
                    "--sub",
                    actor,
                    "--for",
                    "1h",
                ],
            );
            assert!(out.status.success(), "{:?}", text(&out));
        }
        let out = cm(
            &api.url,
            root,
            &["--epoch", "demo", "claim", "--lane", "run"],
        );
        assert!(out.status.success(), "{:?}", text(&out));
        let reqs = api.requests();
        let start = reqs
            .iter()
            .rev()
            .find(|r| r.path.ends_with("/starts"))
            .unwrap_or_else(|| panic!("{:?}", text(&out)));
        assert_eq!(start.claims()["sub"], actor);
        assert_eq!(start.claims()["lane"], "run");
    }
}
