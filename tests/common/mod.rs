//! A stand-in for the API inside the test: it answers with the shapes the vendored
//! document gives, and keeps every request it was sent.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

pub struct StandIn {
    pub url: String,
    pub seen: Arc<Mutex<Vec<Request>>>,
}

impl StandIn {
    /// Serves on 127.0.0.1:0, answering each request with `answer`.
    pub fn start<B: Into<Vec<u8>>>(
        answer: impl Fn(&Request, usize) -> (u16, B) + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() || first.is_empty() {
                    continue;
                }
                let mut parts = first.split_whitespace();
                let (method, path) = (
                    parts.next().unwrap_or("").to_owned(),
                    parts.next().unwrap_or("").to_owned(),
                );
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.push((k.trim().to_owned(), v.trim().to_owned()));
                    }
                }
                let length = headers
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                    .and_then(|(_, v)| v.parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request = Request {
                    method,
                    path,
                    headers,
                    body: String::from_utf8(body).unwrap(),
                };
                let n = kept.lock().unwrap().len();
                kept.lock().unwrap().push(request.clone());
                let (status, body) = answer(&request, n);
                let body: Vec<u8> = body.into();
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self { url, seen }
    }

    pub fn requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }
}

pub fn problem(code: &str, sentence: &str) -> String {
    serde_json::json!({"code": code, "sentence": sentence}).to_string()
}

pub const HEALTH: &str = r#"{"version":"0.1.0","schema":1,"min_client":"0.20.0"}"#;

/// Runs the built `cm` with the stand-in's address and a token folder.
pub fn cm(url: &str, tokens: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .args(args)
        .output()
        .unwrap()
}

/// As `cm`, with `bin` first on `PATH`: stand-in tools found before the real ones.
pub fn cm_with_path(url: &str, tokens: &Path, bin: &Path, args: &[&str]) -> Output {
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    Command::new(env!("CARGO_BIN_EXE_cm"))
        .env("CM_API", url)
        .env("CM_TOKEN_DIR", tokens)
        .env("PATH", path)
        .args(args)
        .output()
        .unwrap()
}

/// Writes an executable shell script `name` into `bin`.
pub fn tool(bin: &Path, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(bin).unwrap();
    let path = bin.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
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
