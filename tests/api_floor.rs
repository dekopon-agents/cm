//! `cm api floor`, as cm's CI runs it, in a scratch repository.

#![allow(clippy::disallowed_methods)]

mod common;

use common::{cm_command, text};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

const DOCUMENT: &str = include_str!("../openapi/cm-api.json");

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Ada Example",
            "-c",
            "user.email=ada@example.net",
        ])
        .args(args)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "{args:?}");
}

fn commit(dir: &Path, version: &str, document: &Value) {
    fs::create_dir_all(dir.join("openapi")).unwrap();
    fs::write(dir.join("openapi/cm-api.json"), document.to_string()).unwrap();
    let manifest = format!("[package]\nname = \"cm\"\nversion = \"{version}\"\n");
    fs::write(dir.join("Cargo.toml"), manifest).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", "A change"]);
}

/// What it prints and what it says, with no API and no token anywhere.
fn floor(dir: &Path) -> (bool, String, String) {
    let out = cm_command()
        .current_dir(dir)
        .env("CM_TOKEN_DIR", "tokens")
        .args(["api", "floor"])
        .output()
        .unwrap();
    let (stdout, stderr) = text(&out);
    (out.status.success(), stdout, stderr)
}

#[test]
fn the_floor_is_measured_from_the_newest_release_tag() {
    let scratch = tempfile::tempdir().unwrap();
    let dir = scratch.path();
    git(dir, &["init", "-q"]);
    let mut document: Value = serde_json::from_str(DOCUMENT).unwrap();
    commit(dir, "0.4.0", &document);
    for other in ["cm-ci-9.9.9", "v9.9.9"] {
        git(dir, &["tag", other]);
    }
    let (ok, _, said) = floor(dir);
    assert!(!ok && said.contains("no tag cm-X.Y.Z"), "{said}");

    git(dir, &["tag", "cm-0.4.0"]);
    document["info"]["version"] = json!("9.9.9");
    commit(dir, "0.4.0", &document);
    let patch = (true, "{\"bump\":\"patch\"}\n".to_owned(), String::new());
    assert_eq!(floor(dir), patch);

    document["components"]["schemas"]["Health"]["properties"]["extra"] = json!({"type": "string"});
    commit(dir, "0.4.0", &document);
    let (ok, printed, said) = floor(dir);
    assert!(ok, "{said}");
    assert_eq!(printed, "{\"bump\":\"minor\"}\n");
    assert!(said.starts_with("cm api floor: since cm-0.4.0: "), "{said}");

    // Released: the next is measured from it, by number and not by name.
    git(dir, &["tag", "-a", "-m", "Released", "cm-0.10.0"]);
    git(dir, &["tag", "cm-0.9.0", "HEAD~2"]);
    commit(dir, "0.4.0", &document);
    assert_eq!(floor(dir), patch);
    document["x-cm-grants"]["format"] = json!(2);
    commit(dir, "0.4.0", &document);
    let (ok, printed, said) = floor(dir);
    assert!(ok && said.contains("x-cm-grants.format"), "{said}");
    assert_eq!(printed, "{\"bump\":\"minor\"}\n");
}
