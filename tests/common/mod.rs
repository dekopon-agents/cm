//! Integration test helpers for the built client.

#![allow(dead_code)]

mod stand_in;
pub mod telemetry;

pub use stand_in::*;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// Runs the built `cm` with the stand-in's address and a token folder.
pub fn cm(url: &str, tokens: &Path, args: &[&str]) -> Output {
    cm_command()
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .args(args)
        .output()
        .unwrap()
}

/// As `cm`, with `bin` first on `PATH`: stand-in tools found before the real ones.
pub fn cm_with_path(url: &str, tokens: &Path, bin: &Path, args: &[&str]) -> Output {
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    cm_command()
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .env("PATH", path)
        .args(args)
        .output()
        .unwrap()
}

pub fn cm_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cm"));
    telemetry::isolate(&mut command);
    command
}

/// Writes an executable shell script `name` into `bin`.
pub fn tool(bin: &Path, name: &str, script: &str) {
    std::fs::create_dir_all(bin).unwrap();
    executable(&bin.join(name), &format!("#!/bin/sh\n{script}\n"));
}

/// Writes `text` to `path` as an executable, in a child process. Tests run in parallel
/// threads, and a file this process held open for writing is inherited by every child
/// another thread forks until that child execs: running the file in that window fails
/// with ETXTBSY on Linux. A file only a child ever opened for writing has no such window.
pub fn executable(path: &Path, text: &str) {
    let mut child = Command::new("sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success(), "writing {path:?}");
}

/// Copies the executable `from` to `to` in a child process, for the reason `executable`
/// gives.
pub fn copy_executable(from: &Path, to: &Path) {
    let status = Command::new("cp").arg(from).arg(to).status().unwrap();
    assert!(status.success(), "copying {from:?}");
}

pub fn text(out: &Output) -> (String, String) {
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

pub fn sh(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A checkout with a bare `origin`, `files` committed and pushed to main.
pub fn repository(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    sh(dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    sh(&work, &["init", "-q", "-b", "main"]);
    sh(&work, &["config", "user.email", "t@example.invalid"]);
    sh(&work, &["config", "user.name", "t"]);
    sh(
        &work,
        &[
            "remote",
            "add",
            "origin",
            dir.join("origin.git").to_str().unwrap(),
        ],
    );
    commit(&work, files, "start");
    work
}

pub const DIRECT_GRANT: (&str, &str) = (".cm-direct.toml", "repository = \"o/r\"\n");

pub fn commit(work: &Path, files: &[(&str, &str)], message: &str) -> String {
    for (path, text) in files {
        let path = work.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    sh(work, &["add", "--all"]);
    sh(work, &["commit", "-q", "--allow-empty", "-m", message]);
    sh(work, &["push", "-q", "origin", "HEAD:main"]);
    sh(work, &["rev-parse", "HEAD"])
}

/// Mints a token with a fresh key into `tokens`.
pub fn token(tokens: &Path, epoch: &str, scope: &str, lane: Option<&str>) {
    let key = tokens.join("signing.pem");
    if !key.exists() {
        let out = cm(
            "http://127.0.0.1:1",
            tokens,
            &["key", "new", "--out", key.to_str().unwrap()],
        );
        assert!(out.status.success(), "{:?}", text(&out));
    }
    let mut args = vec![
        "--epoch",
        epoch,
        "token",
        "mint",
        "--key",
        key.to_str().unwrap(),
        "--scope",
        scope,
        "--for",
        "1h",
    ];
    if let Some(lane) = lane {
        args.extend(["--lane", lane]);
    }
    let out = cm("http://127.0.0.1:1", tokens, &args);
    assert!(out.status.success(), "{:?}", text(&out));
}

/// The service's rules for a claim's adopted files and its one report: a report naming a
/// revision the store was not given is refused `unregistered` and writes nothing; the first
/// report closes the claim, so a registration under it is then refused `not_holder`; the
/// same report again answers the first receipt, and another is refused `key_reused`.
#[derive(Default)]
pub struct Store {
    registered: Vec<(String, String)>,
    reports: Vec<(String, serde_json::Value)>,
}

impl Store {
    /// The answer to a registration or a report, or `None` for any other call.
    pub fn answer(&mut self, req: &Request) -> Option<(u16, String)> {
        let (path, query) = req.path.split_once('?').unwrap_or((&req.path, ""));
        let first = |claim: &str, reports: &[(String, serde_json::Value)]| {
            let first = reports.iter().find(|(c, _)| c == claim);
            first.map(|(_, body)| body.clone())
        };
        if let Some(name) = path.strip_prefix("/v1/revisions/") {
            if name.ends_with("/accept") {
                return None;
            }
            let claim = query.strip_prefix("claim=").unwrap_or_default();
            if first(claim, &self.reports).is_some() {
                return Some((403, problem("not_holder", "the claim is closed")));
            }
            let body = req.json();
            let commit = body["commit"].as_str().unwrap_or_default();
            let reference = format!("cmrn::{name}@{commit}");
            let hash = body["hash"].as_str().unwrap_or_default().to_owned();
            self.registered.push((reference.clone(), hash.clone()));
            let registered = serde_json::json!({"reference": reference, "hash": hash});
            return Some((200, registered.to_string()));
        }
        let claim = path.strip_suffix("/result")?.rsplit('/').next()?;
        let body = req.json();
        let receipt = serde_json::json!({"kind": "submitted", "card": "card-1", "submission": 1});
        let written = |repeated: bool| {
            let written =
                serde_json::json!({"repeated": repeated, "receipt": receipt, "opened": []});
            Some((200, written.to_string()))
        };
        match first(claim, &self.reports) {
            Some(first) if first == body => return written(true),
            Some(_) => return Some((409, problem("key_reused", "the claim reported otherwise"))),
            None => {}
        }
        let pins = body["adopts"].as_array().cloned().unwrap_or_default();
        let unregistered = pins.iter().any(|pin| {
            !self.registered.iter().any(|(reference, hash)| {
                pin["reference"] == reference.as_str() && pin["hash"] == hash.as_str()
            })
        });
        if unregistered {
            return Some((
                409,
                problem("unregistered", "a revision the store was not given"),
            ));
        }
        self.reports.push((claim.to_owned(), body));
        written(false)
    }
}
