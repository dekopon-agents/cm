//! `cm epoch preview` against a stand-in API: what it sends from the disk, what it prints, and
//! what stops it.

#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::path::PathBuf;
use std::process::Output;

use common::*;
use serde_json::{Value, json};

const TABLE: &str = r#"
[files]
"template/frame" = "recipes/frame.md"
"rule/rubric" = "recipes/rubric.toml"

[[lanes]]
worker = "model"
kit = { harness = "codex", model = "model-a", effort = "high", recipe = { template = "frame", rules = ["rubric"], skills = [] } }
limits = { capacity = 1, lease = 3600, attempts = 3 }
lane = { name = "lane-a", asks = 2, preflight = false, after = [], adopts = false }
"#;
const CARD: &str = "+++\nname = \"cmrn:demo:card/card-1\"\n+++\nDo it.\n";

/// A checkout with a table, its recipe files and a card on main, and a read token alone.
struct Scene {
    dir: tempfile::TempDir,
    work: PathBuf,
}

impl Scene {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let work = repository(
            dir.path(),
            &[
                ("epochs/demo.toml", TABLE),
                ("recipes/frame.md", "{{card}}\n"),
                ("recipes/rubric.toml", "rows\n"),
                ("cards/demo/card-1.md", CARD),
            ],
        );
        token(&dir.path().join("tokens"), "demo", "read", None);
        Self { dir, work }
    }

    fn preview(&self, api: &StandIn, more: &[&str]) -> Output {
        let (table, card) = (
            self.work.join("epochs/demo.toml"),
            self.work.join("cards/demo/card-1.md"),
        );
        let mut args = vec!["--epoch", "demo", "epoch", "preview"];
        args.extend([table.to_str().unwrap(), "--lane", "lane-a"]);
        args.extend(["--file", card.to_str().unwrap()]);
        args.extend(more);
        cm(&api.url, &self.dir.path().join("tokens"), &args)
    }
}

/// A worker's claim, a ship gate's with no packet, and the merge worker's.
fn answer() -> Value {
    let pins = json!([{"reference": "cmrn::template/frame@0123", "hash": "01"}]);
    let engine = json!({"harness": "codex", "model": "model-a", "effort": "high"});
    json!({"claims": [
        {"lane": "lane-a", "card": "card-1", "card_kind": "work", "packet": "Do it, café.\n",
            "hash": "02", "pins": pins, "engine": engine},
        {"lane": "ship", "card": "card-1~ship~1", "card_kind": "ship", "pins": []},
        {"lane": "merge", "card": "card-1", "card_kind": "work", "packet": "Merge it.\n",
            "hash": "03", "pins": pins, "engine": engine},
    ]})
}

fn api() -> StandIn {
    StandIn::start(|_, _| (200, answer().to_string()))
}

#[test]
fn a_preview_sends_the_table_its_files_and_the_card_as_they_are_on_disk() {
    let scene = Scene::new();
    let table = TABLE.replace("asks = 2", "asks = 7");
    let card = CARD.replace("Do it.", "Do it twice.");
    for (path, text) in [
        ("epochs/demo.toml", table.as_str()),
        ("recipes/frame.md", "Edited: {{card}}\n"),
        ("cards/demo/card-1.md", card.as_str()),
    ] {
        fs::write(scene.work.join(path), text).unwrap();
    }
    let before = sh(&scene.work, &["count-objects", "-v"]);
    let api = api();
    let out = scene.preview(&api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    assert_eq!(sh(&scene.work, &["count-objects", "-v"]), before);

    let sent = api.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, "POST");
    assert_eq!(sent[0].path, "/v1/epochs/demo/cards/card-1/preview");
    let body = sent[0].json();
    assert_eq!(body["lane"], "lane-a");
    assert_eq!(body["lanes"].as_array().unwrap().len(), 1);
    assert_eq!(body["lanes"][0]["lane"]["asks"], 7);
    assert_eq!(body["lanes"][0]["lane"]["preflight"], Value::Null);
    let file = |path: &str, text: &str| {
        // The file's blob id, as Git gives it for the bytes on disk.
        let id = sh(&scene.work, &["hash-object", "--no-filters", path]);
        assert_eq!(id.len(), 40);
        (json!(path), json!(text), json!(id))
    };
    let seen = |f: &Value| (f["path"].clone(), f["text"].clone(), f["commit"].clone());
    let drafts = body["drafts"].as_array().unwrap();
    assert_eq!(drafts.len(), 2);
    assert_eq!(
        (&drafts[0]["kind"], &drafts[0]["id"]),
        (&json!("rule"), &json!("rubric"))
    );
    assert_eq!(
        seen(&drafts[0]["file"]),
        file("recipes/rubric.toml", "rows\n")
    );
    assert_eq!(
        (&drafts[1]["kind"], &drafts[1]["id"]),
        (&json!("template"), &json!("frame"))
    );
    assert_eq!(
        seen(&drafts[1]["file"]),
        file("recipes/frame.md", "Edited: {{card}}\n")
    );
    assert_eq!(seen(&body["file"]), file("cards/demo/card-1.md", &card));
}

#[test]
fn a_preview_prints_a_line_a_claim_and_the_whole_answer_as_json() {
    let scene = Scene::new();
    let api = api();
    let out = scene.preview(&api, &[]);
    assert!(out.status.success(), "{:?}", text(&out));
    // Bytes, not characters: the é is two.
    assert_eq!(
        text(&out).0,
        "lane-a card-1 work 14 bytes\nship card-1~ship~1 ship no packet\nmerge card-1 work 10 bytes\n"
    );
    let out = scene.preview(&api, &["--json"]);
    assert!(out.status.success(), "{:?}", text(&out));
    let printed: Value = serde_json::from_str(&text(&out).0).unwrap();
    assert_eq!(printed, answer());
}

#[test]
fn a_preview_names_every_file_it_cannot_read_and_sends_nothing() {
    let scene = Scene::new();
    for path in [
        "recipes/frame.md",
        "recipes/rubric.toml",
        "cards/demo/card-1.md",
    ] {
        fs::remove_file(scene.work.join(path)).unwrap();
    }
    let api = api();
    let out = scene.preview(&api, &[]);
    assert!(!out.status.success());
    let (stdout, stderr) = text(&out);
    assert_eq!(stdout, "");
    for path in [
        "recipes/frame.md",
        "recipes/rubric.toml",
        "cards/demo/card-1.md",
    ] {
        assert!(stderr.contains(path), "{stderr}");
    }
    assert!(stderr.contains("Nothing was sent"), "{stderr}");
    assert!(api.requests().is_empty());
}

#[test]
fn a_preview_the_api_refuses_shows_its_code_and_sentence() {
    let scene = Scene::new();
    let api = StandIn::start(|_, _| (409, problem("rely_on_missing", "card-1 relies on card-0")));
    let out = scene.preview(&api, &[]);
    assert!(!out.status.success());
    assert_eq!(
        text(&out),
        (
            String::new(),
            "cm: refused rely_on_missing: card-1 relies on card-0\n".to_owned()
        )
    );
    assert_eq!(api.requests().len(), 1);
}

#[test]
fn the_help_says_what_a_preview_reads_and_apply_names_it() {
    let help = |command: &str| {
        let out = cm_command()
            .args(["epoch", command, "--help"])
            .output()
            .unwrap();
        text(&out)
            .0
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    let preview = help("preview");
    for said in [
        "Writes nothing",
        "committed or not",
        "one card down one lane",
        "--json has the packet texts",
    ] {
        assert!(preview.contains(said), "{said}: {preview}");
    }
    assert!(help("apply").contains("cm epoch preview"));
}
