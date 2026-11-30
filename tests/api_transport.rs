//! API mode against a controlled loopback fixture.
//!
//! The fixture is a scripted HTTP endpoint that records every request it
//! receives. It stands in for a Campaign API service only to control replies:
//! a different catalog, a different handler schema, a dropped reply, a
//! refusal. Each run puts a fake `git` and `gh` first on PATH and starts in an
//! empty directory, so any fallback to the Git backend or any local write
//! would be visible.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const CATALOG: &[u8] = include_bytes!("../schemas/auth/scopes.v1.json");
const JWT_SCHEMA: &[u8] = include_bytes!("../schemas/auth/jwt-claims.v1.schema.json");
/// The same-version catalog at af9ea2ea55313fe662125b8a4968d2c28acdea8a.
const OLDER_CATALOG: &[u8] = include_bytes!("fixtures/api/scopes.v1.af9ea2ea.json");

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    authorized: bool,
    body: Vec<u8>,
}

enum Reply {
    Json(u16, Value),
    Bytes(Vec<u8>),
    /// Read the whole request, then close without answering.
    Drop,
}

type Script = dyn Fn(&Seen, &[Seen]) -> Option<Reply> + Send + Sync;

struct Fixture {
    address: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

fn attempt(phase: &str) -> Value {
    json!({
        "campaign_id": "demo", "card_id": "k", "attempt_id": "att-1", "operation_id": "op-1",
        "phase": phase, "provider": "p", "namespace": "n", "resource": "demo/k",
        "payload_sha256": "00", "native_id": (phase == "SETTLED").then_some("run-1"),
        "physical_attempts": [], "location": "/api/v1/campaigns/demo/attempts/att-1",
    })
}

fn card(phase: &str, hold: Option<&str>) -> Value {
    let started = phase != "ready";
    json!({
        "campaign_id": "demo", "card_id": "k", "revision": 2, "phase": phase, "title": "t",
        "resource": "demo/k", "review": "none",
        "attempt_id": started.then_some("att-1"), "operation_id": started.then_some("op-1"),
        "next_action": (phase == "ready").then_some("startSession"),
        "hold": hold.map(|reason| json!({
            "reason": reason, "detail": "d", "next_action": "requestReconciliation",
            "next_actor": "a", "resume_evidence": "e",
        })),
    })
}

/// A service made for this cm build: the bundled catalog and claims schema,
/// and the handler schema this build's client was generated from.
fn compatible(seen: &Seen, _: &[Seen]) -> Option<Reply> {
    Some(match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/auth/scopes.json") => Reply::Bytes(CATALOG.to_vec()),
        ("GET", "/auth/jwt.schema.json") => Reply::Bytes(JWT_SCHEMA.to_vec()),
        ("GET", "/health/lineage") => Reply::Json(
            200,
            json!({"openapi_sha256": cm::api::BOUND_OPENAPI_SHA256}),
        ),
        ("GET", "/api/v1/campaigns/demo/cards/k") => Reply::Json(200, card("ready", None)),
        ("POST", "/api/v1/campaigns/demo/cards/k/sessions") => {
            Reply::Json(202, attempt("PREPARED"))
        }
        ("GET", "/api/v1/campaigns/demo/attempts/att-1") => Reply::Json(200, attempt("SETTLED")),
        ("POST", "/api/v1/campaigns") => Reply::Json(
            200,
            json!({"campaign_id": "demo", "revision": 1, "phase": "draft", "title": "demo"}),
        ),
        _ => return None,
    })
}

impl Fixture {
    fn start(script: impl Fn(&Seen, &[Seen]) -> Option<Reply> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (log, script): (_, Arc<Script>) = (seen.clone(), Arc::new(script));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                serve(stream, &log, &*script);
            }
        });
        Self { address, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn posts(&self) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|s| s.method == "POST")
            .collect()
    }
}

fn serve(mut stream: TcpStream, log: &Mutex<Vec<Seen>>, script: &Script) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut words = line.split_whitespace();
    let (method, path) = (
        words.next().unwrap().to_owned(),
        words.next().unwrap().to_owned(),
    );
    let (mut length, mut authorized) = (0, false);
    loop {
        let mut header = String::new();
        reader.read_line(&mut header).unwrap();
        let header = header.trim_end().to_ascii_lowercase();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse().unwrap();
        }
        authorized |= header.starts_with("authorization: bearer ");
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    let seen = Seen {
        method,
        path,
        authorized,
        body,
    };
    let reply = {
        let mut log = log.lock().unwrap();
        let reply = script(&seen, &log).or_else(|| compatible(&seen, &log));
        log.push(seen);
        reply
    };
    let (status, kind, body) = match reply {
        Some(Reply::Drop) => return,
        Some(Reply::Json(status, value)) => {
            (status, "application/json", value.to_string().into_bytes())
        }
        Some(Reply::Bytes(bytes)) => (200, "application/json", bytes),
        None => (
            404,
            "application/json",
            br#"{"code":"not-found","message":"no route"}"#.to_vec(),
        ),
    };
    let head = format!(
        "HTTP/1.1 {status} Fixture\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}

struct Run {
    output: Output,
    stdout: String,
    stderr: String,
}

/// Run the real cm binary in API mode against the fixture.
fn cm(fixture: &Fixture, args: &[&str]) -> Run {
    let scratch = tempfile::tempdir().unwrap();
    let (cwd, tools) = (scratch.path().join("cwd"), scratch.path().join("tools"));
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&tools).unwrap();
    let marker = scratch.path().join("git-backend-was-used");
    for tool in ["git", "gh"] {
        let script = format!("#!/bin/sh\ntouch '{}'\nexit 97\n", marker.display());
        std::fs::write(tools.join(tool), script).unwrap();
        Command::new("chmod")
            .arg("755")
            .arg(tools.join(tool))
            .status()
            .unwrap();
    }
    let token = scratch.path().join("token");
    std::fs::write(&token, "header.payload.signature\n").unwrap();
    let path = format!("{}:{}", tools.display(), std::env::var("PATH").unwrap());
    let output = Command::new(env!("CARGO_BIN_EXE_cm"))
        .args(["--mode", "api", "--api-campaign", "demo"])
        .args(["--api-endpoint", &fixture.address.to_string()])
        .args(["--api-token-file", token.to_str().unwrap()])
        .args(args)
        .current_dir(&cwd)
        .env("PATH", path)
        .env("HOME", scratch.path())
        .env_remove("GIT_DIR")
        .output()
        .unwrap();
    assert!(!marker.exists(), "API mode fell back to the Git backend");
    assert_eq!(
        std::fs::read_dir(&cwd).unwrap().count(),
        0,
        "API mode wrote to the working directory"
    );
    assert!(no_git_state(scratch.path()), "API mode created Git state");
    Run {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        output,
    }
}

fn no_git_state(root: &Path) -> bool {
    !root.join(".git").exists() && !root.join("cwd/.git").exists() && !root.join("cwd/.cm").exists()
}

const PREFLIGHT: [&str; 3] = [
    "/auth/scopes.json",
    "/auth/jwt.schema.json",
    "/health/lineage",
];

fn only_public_reads(seen: &[Seen]) -> bool {
    seen.iter()
        .all(|s| s.method == "GET" && PREFLIGHT.contains(&s.path.as_str()) && !s.authorized)
}

#[test]
fn a_compatible_pair_launches_once_and_polls_the_original_attempt() {
    let fixture = Fixture::start(|_, _| None);
    let run = cm(&fixture, &["launch", "k"]);
    assert!(run.output.status.success(), "{}", run.stderr);
    assert!(
        run.stdout.contains("attempt att-1 operation op-1 SETTLED"),
        "{}",
        run.stdout
    );
    let seen = fixture.seen();
    // Compatibility is established by public reads before anything else.
    assert!(only_public_reads(&seen[..3]), "{seen:?}");
    assert!(seen[3..].iter().all(|s| s.authorized));
    let posts = fixture.posts();
    assert_eq!(posts.len(), 1);
    let body: Value = serde_json::from_slice(&posts[0].body).unwrap();
    assert_eq!(
        body,
        json!({"command_id": "cm-launch-demo-k-r2", "expected_revision": 2})
    );
    // The 202 location is the attempt cm then reads.
    assert_eq!(
        seen.last().unwrap().path,
        "/api/v1/campaigns/demo/attempts/att-1"
    );
}

#[test]
fn an_older_catalog_with_the_same_claims_schema_refuses_before_any_mutation() {
    assert_eq!(
        format!("{:x}", Sha256::digest(OLDER_CATALOG)),
        "d2f33d67727ffeb001338d24da1f3904eaa87c83d70d5683a460401a800ee706"
    );
    assert!(OLDER_CATALOG.windows(12).any(|w| w == br#""version": 1"#));
    let fixture = Fixture::start(|seen, _| {
        (seen.path == "/auth/scopes.json").then(|| Reply::Bytes(OLDER_CATALOG.to_vec()))
    });
    for command in [&["launch", "k"][..], &["init"], &["sync"], &["next"]] {
        let run = cm(&fixture, command);
        assert_eq!(run.output.status.code(), Some(1), "{command:?}");
        assert!(run.stderr.contains("api-compatibility"), "{}", run.stderr);
        assert!(
            run.stderr.contains("scope catalog mismatch"),
            "{}",
            run.stderr
        );
    }
    assert!(only_public_reads(&fixture.seen()), "{:?}", fixture.seen());
    assert!(fixture.posts().is_empty());
}

#[test]
fn a_changed_handler_schema_with_the_same_catalog_refuses_before_any_mutation() {
    let fixture = Fixture::start(|seen, _| {
        (seen.path == "/health/lineage")
            .then(|| Reply::Json(200, json!({"openapi_sha256": "0".repeat(64)})))
    });
    let run = cm(&fixture, &["launch", "k"]);
    assert_eq!(run.output.status.code(), Some(1));
    assert!(run.stderr.contains("api-compatibility"), "{}", run.stderr);
    assert!(
        run.stderr.contains("handler schema mismatch"),
        "{}",
        run.stderr
    );
    assert!(only_public_reads(&fixture.seen()), "{:?}", fixture.seen());
    // An independently supplied pin that this build was not generated from
    // refuses without a single request.
    let quiet = Fixture::start(|_, _| None);
    let run = cm(
        &quiet,
        &["--api-schema-sha256", &"1".repeat(64), "launch", "k"],
    );
    assert_eq!(run.output.status.code(), Some(1));
    assert!(run.stderr.contains("api-compatibility"), "{}", run.stderr);
    assert!(quiet.seen().is_empty());
}

#[test]
fn a_lost_reply_resends_the_identical_envelope_once_after_rechecking_compatibility() {
    let fixture = Fixture::start(|seen, before| {
        let earlier_posts = before.iter().filter(|s| s.method == "POST").count();
        (seen.method == "POST" && earlier_posts == 0).then_some(Reply::Drop)
    });
    let run = cm(&fixture, &["launch", "k"]);
    assert!(run.output.status.success(), "{}", run.stderr);
    assert!(run.stdout.contains("operation op-1"), "{}", run.stdout);
    let seen = fixture.seen();
    let posts: Vec<usize> = (0..seen.len())
        .filter(|i| seen[*i].method == "POST")
        .collect();
    assert_eq!(posts.len(), 2, "{seen:?}");
    assert_eq!(seen[posts[0]].path, seen[posts[1]].path);
    assert_eq!(
        seen[posts[0]].body, seen[posts[1]].body,
        "the retry changed the envelope"
    );
    assert!(only_public_reads(&seen[posts[0] + 1..posts[1]]), "{seen:?}");
    assert_eq!(
        posts[1] - posts[0],
        4,
        "exactly the three public reads between the two sends"
    );
}

#[test]
fn a_lost_reply_is_not_resent_to_a_service_that_stopped_being_compatible() {
    let fixture = Fixture::start(|seen, before| {
        let posted = before.iter().any(|s| s.method == "POST");
        match (seen.method.as_str(), seen.path.as_str()) {
            ("POST", _) if !posted => Some(Reply::Drop),
            ("GET", "/auth/scopes.json") if posted => Some(Reply::Bytes(OLDER_CATALOG.to_vec())),
            _ => None,
        }
    });
    let run = cm(&fixture, &["launch", "k"]);
    assert_eq!(run.output.status.code(), Some(1));
    assert!(
        run.stderr
            .contains("the outcome is unknown and the retry was not sent"),
        "{}",
        run.stderr
    );
    assert_eq!(fixture.posts().len(), 1);
}

#[test]
fn a_complete_refusal_ends_the_retry() {
    let fixture = Fixture::start(|seen, _| {
        (seen.method == "POST").then(|| {
            Reply::Json(
                409,
                json!({"code": "conflict", "message": "stale revision: expected 2, current 3"}),
            )
        })
    });
    let run = cm(&fixture, &["launch", "k"]);
    assert_eq!(run.output.status.code(), Some(1));
    assert!(run.stderr.contains("api-refused"), "{}", run.stderr);
    assert!(
        run.stderr.contains("HTTP 409: stale revision"),
        "{}",
        run.stderr
    );
    assert_eq!(fixture.posts().len(), 1);
}

#[test]
fn next_reads_readiness_without_acting_and_sync_names_only_the_stored_operation() {
    let fixture = Fixture::start(|seen, _| match (seen.method.as_str(), seen.path.as_str()) {
        ("GET", "/api/v1/campaigns/demo/readiness") => Some(Reply::Json(
            200,
            json!({
                "campaign": {"campaign_id": "demo", "revision": 2, "phase": "approved", "title": "t"},
                "cards": [card("started", Some("original-operation-unresolved"))],
            }),
        )),
        ("POST", "/api/v1/campaigns/demo/reconciliation") => Some(Reply::Json(
            202,
            json!({
                "reconciliation_id": "rec-1", "campaign_id": "demo", "operation_id": "op-1",
                "attempt_id": "att-1", "state": "pending",
                "location": "/api/v1/campaigns/demo/attempts/att-1",
            }),
        )),
        _ => None,
    });
    // `next --act` prints the coordinator's actions, exits 1 while any remain
    // and sends nothing that could change state.
    let run = cm(&fixture, &["next", "--act"]);
    assert_eq!(
        (run.output.status.code(), run.stdout.trim()),
        (Some(1), "sync")
    );
    assert!(fixture.posts().is_empty());
    let run = cm(&fixture, &["--json", "next"]);
    let printed: Value = serde_json::from_str(&run.stdout).unwrap();
    assert_eq!(printed["ok"], true);
    assert_eq!(
        printed["readiness"]["cards"][0]["hold"]["reason"],
        "original-operation-unresolved"
    );
    assert!(fixture.posts().is_empty());

    let run = cm(&fixture, &["sync"]);
    assert!(run.output.status.success(), "{}", run.stderr);
    let posts = fixture.posts();
    assert_eq!(posts.len(), 1);
    let body: Value = serde_json::from_slice(&posts[0].body).unwrap();
    assert_eq!(body["operation_id"], "op-1");
    assert!(
        body["command_id"]
            .as_str()
            .unwrap()
            .starts_with("cm-sync-op-1-")
    );
    assert_eq!(
        body.as_object().unwrap().len(),
        2,
        "sync named something besides the operation"
    );
    assert!(
        run.stdout.contains("operation op-1 SETTLED"),
        "{}",
        run.stdout
    );

    let run = cm(&fixture, &["attempt", "att-1"]);
    assert!(run.stdout.contains("attempt att-1 operation op-1 SETTLED"));
    let run = cm(&fixture, &["init"]);
    assert!(
        run.stdout.contains("campaign demo draft r1"),
        "{}{}",
        run.stdout,
        run.stderr
    );
}

#[test]
fn commands_without_a_binding_and_api_options_without_api_mode_send_nothing() {
    let fixture = Fixture::start(|_, _| None);
    for command in [
        &["close"][..],
        &["advance", "k", "done"],
        &["launch", "k", "--cap-min", "5"],
    ] {
        let run = cm(&fixture, command);
        assert_eq!(run.output.status.code(), Some(1), "{command:?}");
        assert!(
            run.stderr.contains("api-unsupported-command"),
            "{}",
            run.stderr
        );
    }
    assert!(fixture.seen().is_empty());
    let scratch = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_cm"))
        .args(["--api-endpoint", &fixture.address.to_string(), "next"])
        .current_dir(scratch.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("require explicit --mode api"));
    assert!(fixture.seen().is_empty());
}
