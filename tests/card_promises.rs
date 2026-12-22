//! The promise list belongs to a particular draft, even outside a checkout.
#![allow(clippy::disallowed_methods)]

mod common;

use std::fs;
use std::path::Path;
use std::process::Output;

use common::{cm_command, text};
use serde_json::{Value, json};

const BODY: &str = "Print the total in cents.";
const CARD: &str = "+++\nname = 'total'\n+++\nPrint the total in cents.\r\n";
const DIGEST: &str = "fb012b8da14ca0ddf3ad74c1bbbaf7dc30b4e8e51b76ef057d1c8fe201331eaf";

fn declaration() -> Value {
    json!({
        "version": 1,
        "card_sha256": DIGEST,
        "ambition": "unknown",
        "source": "unknown",
        "promises": [
            {"id": "z", "statement": "  Include café sales.\n", "verification": "Add 2 and 3. Expect 5."},
            {"id": "a", "statement": "Show cents.", "verification": "unknown"}
        ]
    })
}

fn run(dir: &Path) -> Output {
    cm_command()
        .current_dir(dir)
        .env_clear()
        .env("HOME", dir)
        .env("PATH", "")
        .args([
            "card",
            "promises",
            "--file",
            "total.md",
            "--declaration",
            "list.json",
        ])
        .output()
        .unwrap()
}

fn refused(dir: &Path, fields: &[&str]) {
    let out = run(dir);
    let (stdout, stderr) = text(&out);
    assert!(!out.status.success(), "{stdout}");
    assert!(stdout.is_empty(), "{stdout}");
    assert!(!stderr.contains(BODY), "{stderr}");
    for field in fields {
        assert!(stderr.contains(field), "missing {field} in {stderr}");
    }
}

#[test]
fn round_trip_binds_the_exact_bytes_and_leaves_both_files_alone() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    let card = dir.join("total.md");
    let list = dir.join("list.json");
    let written = serde_json::to_string_pretty(&declaration()).unwrap();
    fs::write(&list, &written).unwrap();
    fs::write(&card, CARD.replace("\r\n", "\n")).unwrap();
    refused(dir, &["card_sha256", "match"]);
    fs::write(&card, CARD).unwrap();
    let out = run(dir);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stderr}");
    assert!(stderr.is_empty(), "{stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap(),
        declaration()
    );
    assert_eq!(fs::read_to_string(card).unwrap(), CARD);
    assert_eq!(fs::read_to_string(list).unwrap(), written);
    assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
}

#[test]
fn every_field_is_required_and_typed() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::write(dir.join("total.md"), CARD).unwrap();
    for path in ["", "/promises/1"] {
        for key in declaration()
            .pointer(path)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
        {
            let mut bad = declaration();
            let object = bad.pointer_mut(path).unwrap().as_object_mut().unwrap();
            object.remove(key);
            fs::write(dir.join("list.json"), bad.to_string()).unwrap();
            refused(dir, &[key]);
            for wrong in [Value::Null, json!(true)] {
                bad.pointer_mut(path).unwrap()[key] = wrong;
                fs::write(dir.join("list.json"), bad.to_string()).unwrap();
                refused(dir, &[key]);
            }
        }
    }
}

#[test]
fn refuses_invalid_shapes_versions_and_wording() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::write(dir.join("total.md"), CARD).unwrap();
    for (path, value, field) in [
        ("", json!([]), "object"),
        ("/version", json!(2), "version"),
        ("/version", json!(1.0), "version"),
        ("/version", json!("1"), "version"),
        ("/card_sha256", json!("abc"), "card_sha256"),
        ("/card_sha256", json!(DIGEST.to_uppercase()), "card_sha256"),
        ("/ambition", json!(" "), "ambition"),
        ("/source", json!("\t"), "source"),
        ("/promises", json!([]), "promises"),
        ("/promises/0", json!(["x", "text", "test"]), "promises[0]"),
        ("/promises/1/id", json!(""), "promises[1].id"),
        ("/promises/1/id", json!("z"), "promises[1].id"),
        (
            "/promises/1/statement",
            json!("\n"),
            "promises[1].statement",
        ),
        (
            "/promises/1/statement",
            json!("unknown"),
            "promises[1].statement",
        ),
        (
            "/promises/1/verification",
            json!(" "),
            "promises[1].verification",
        ),
    ] {
        let mut bad = declaration();
        *bad.pointer_mut(path).unwrap() = value;
        fs::write(dir.join("list.json"), bad.to_string()).unwrap();
        refused(dir, &[field]);
    }
}

#[test]
fn names_unknown_keys_and_conflicts_together() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::write(dir.join("total.md"), CARD).unwrap();
    for field in ["version", "statement"] {
        let key = format!(r#""{field}":"#);
        let repeated = declaration()
            .to_string()
            .replacen(&key, &format!("{key}null,{key}"), 1);
        fs::write(dir.join("list.json"), repeated).unwrap();
        refused(dir, &[field, "duplicate"]);
    }
    let mut bad = declaration();
    bad["notes"] = Value::Null;
    bad["promises"][0]["proof"] = json!([]);
    bad["promises"][1]["id"] = json!("z");
    bad["source"] = json!(42);
    bad["ambition"] = json!(" ");
    fs::write(dir.join("list.json"), bad.to_string()).unwrap();
    refused(
        dir,
        &["notes", "proof", "promises[1].id", "source", "ambition"],
    );
}

#[test]
fn unreadable_inputs_and_invalid_json_name_the_file() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path();
    fs::write(dir.join("list.json"), declaration().to_string()).unwrap();
    refused(dir, &["total.md"]);
    fs::write(dir.join("total.md"), CARD).unwrap();
    fs::remove_file(dir.join("list.json")).unwrap();
    refused(dir, &["list.json"]);
    fs::write(dir.join("list.json"), "{").unwrap();
    refused(dir, &["list.json", "line"]);
}
