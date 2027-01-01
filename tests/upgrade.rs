//! `cm upgrade` against a local release fixture.

#![allow(clippy::disallowed_methods)]

mod common;

use std::process::Command;

use common::{Reply, StandIn, copy_executable, gzip};

fn target() -> &'static str {
    match (std::env::consts::ARCH, std::env::consts::OS) {
        ("aarch64", "macos") => "aarch64-apple-darwin",
        ("x86_64", "linux") => "x86_64-unknown-linux-musl",
        ("aarch64", "linux") => "aarch64-unknown-linux-musl",
        _ => "unsupported",
    }
}

/// A release archive holding `cm-<version>-<target>/cm`, and its `.sha256` line.
fn release(version: &str, binary: &[u8]) -> (Vec<u8>, String, String) {
    let top = format!("cm-{version}-{}", target());
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::default(),
    ));
    let mut head = tar::Header::new_gnu();
    head.set_size(binary.len() as u64);
    head.set_mode(0o755);
    head.set_cksum();
    archive
        .append_data(&mut head, format!("{top}/cm"), binary)
        .unwrap();
    let bytes = archive.into_inner().unwrap().finish().unwrap();
    let name = format!("{top}.tar.gz");
    let sum = sha256(&bytes);
    (bytes, name.clone(), format!("{sum}  {name}\n"))
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn serve(archive: Vec<u8>, name: String, listed: String) -> StandIn {
    StandIn::start(move |req, _| {
        if req.path.ends_with(".sha256") {
            (200, listed.clone().into_bytes())
        } else if req.path.ends_with(&name) {
            (200, archive.clone())
        } else {
            (404, Vec::new())
        }
    })
}

fn installed() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let binary = dir.path().join("cm");
    copy_executable(std::path::Path::new(env!("CARGO_BIN_EXE_cm")), &binary);
    (dir, binary)
}

#[test]
fn a_wrong_checksum_leaves_the_old_binary_in_place() {
    let (archive, name, _) = release("0.20.9", b"#!/bin/sh\necho new\n");
    let listed = format!("{}  {name}\n", "0".repeat(64));
    let api = serve(archive, name, listed);
    let (_dir, binary) = installed();
    let before = std::fs::read(&binary).unwrap();
    let out = Command::new(&binary)
        .env("CM_RELEASES", &api.url)
        .args(["upgrade", "0.20.9"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not match its sha256"));
    assert_eq!(std::fs::read(&binary).unwrap(), before);
    let paths: Vec<String> = api.requests().iter().map(|r| r.path.clone()).collect();
    assert_eq!(
        paths[0],
        format!("/cm-0.20.9/cm-0.20.9-{}.tar.gz", target())
    );
}

#[test]
fn a_matching_release_replaces_the_binary() {
    let (archive, name, listed) = release("0.20.9", b"#!/bin/sh\necho new\n");
    let api = serve(archive, name, listed);
    let (_dir, binary) = installed();
    let out = Command::new(&binary)
        .env("CM_RELEASES", &api.url)
        .args(["upgrade", "0.20.9"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(std::fs::read(&binary).unwrap(), b"#!/bin/sh\necho new\n");
    let ran = Command::new(&binary).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout), "new\n");
}

#[test]
fn with_no_version_the_api_names_the_oldest_it_accepts_whatever_else_it_answers() {
    let (archive, name, listed) = release("0.20.4", b"#!/bin/sh\necho min\n");
    let releases = serve(archive, name, listed);
    let api = StandIn::start_with(|_, _| {
        Reply::<String>::Gzip(
            200,
            gzip(r#"{"version":2,"schema":1,"a_newer_key":{},"min_client":"0.20.4"}"#),
        )
    });
    let (_dir, binary) = installed();
    let out = Command::new(&binary)
        .env("CM_RELEASES", &releases.url)
        .env("CM_API", &api.url)
        .arg("upgrade")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(api.requests()[0].path, "/health");
    assert_eq!(api.requests()[0].header("accept-encoding"), Some("gzip"));
    for request in releases.requests() {
        assert_eq!(request.header("accept-encoding"), None);
    }
    assert_eq!(std::fs::read(&binary).unwrap(), b"#!/bin/sh\necho min\n");
}
