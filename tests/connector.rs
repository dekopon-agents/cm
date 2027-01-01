//! `cm connector` against the stand-in: a connector's secret goes into a 0600 file, is
//! never printed, is never written over, and is deleted once the API revokes it.

#![allow(clippy::disallowed_methods)]

mod common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Output, Stdio};

use common::*;
use serde_json::json;

const SECRET: &str = "cmc_q8Zr3VnK0aTfYw1sLbE7uXhJ5dPgM2cR9oIeN4tA6yQ";

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// Whether `text` holds the secret or any eight characters of it in a row.
fn leaks(text: &str) -> bool {
    let secret = SECRET.as_bytes();
    secret
        .windows(8)
        .any(|part| text.contains(std::str::from_utf8(part).unwrap()))
}

/// Answers a make as the API does: the connector, its secret and the `ends` it was sent.
fn made(req: &Request) -> (u16, String) {
    let name = req.path.rsplit('/').next().unwrap().to_owned();
    let ends = req.json()["ends"].as_u64().unwrap();
    let body = json!({"connector": name, "secret": SECRET,"scopes":req.json()["scopes"], "made": 1_000, "ends": ends});
    (200, body.to_string())
}

const WORDS: [&str; 4] = ["--template", "traces:words", "--template", "mcp:use"];
const SELECT: &str = "--trace-selection-stdin";

fn local_words(file: &Path) -> [&str; 4] {
    std::fs::write(file, "[templates]\nlocal = [\"traces:words\", \"mcp:use\"]").unwrap();
    ["--templates", file.to_str().unwrap(), "--template", "local"]
}

fn selection(thread: &str) -> serde_json::Value {
    json!({
        "transport":"private-transport", "kind":"private-kind",
        "container":"private-container", "channel":"private-channel",
        "thread":thread, "since":1700000000, "until":1700007200
    })
}

fn issue(api: &StandIn, tokens: &Path, args: &[&str], input: &str) -> Output {
    let mut child = cm_command()
        .env("CM_API", &api.url)
        .env("CM_TOKEN_DIR", tokens)
        .args(["--epoch", "demo", "connector", "add", "fern"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let (stdout, stderr) = text(&out);
    for printed in [&stdout, &stderr] {
        assert!(!leaks(printed));
        for marker in ["private-", "1700000000", "1700007200"] {
            assert!(!printed.contains(marker), "{printed}");
        }
    }
    out
}

#[test]
fn words_binds_one_conversation_from_stdin_with_direct_or_local_scopes() {
    for thread in ["", "private-Thread/42"] {
        for local in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let tokens = dir.path();
            token(tokens, "demo", "admin", None);
            let api = StandIn::start(|req, _| made(req));
            let file = tokens.join("local.toml");
            let mut args = vec!["--for", "15m", SELECT];
            if local {
                args.extend(local_words(&file));
                args.push("--json");
            } else {
                args.extend(WORDS);
            }
            let given = selection(thread);
            let before = now();
            let out = issue(&api, tokens, &args, &format!("{given}\n"));
            assert!(out.status.success(), "{:?}", text(&out));
            let requests = api.requests();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].method, "PUT");
            assert_eq!(requests[0].path, "/v1/connectors/fern");
            let body = requests[0].json();
            let ends = body["ends"].as_u64().unwrap();
            assert!((before + 900..=now() + 900).contains(&ends));
            assert_eq!(
                body,
                json!({"ends":ends,"scopes":["mcp:use","traces:words"],"trace_selection":given})
            );
            let folder = tokens.join("connectors");
            assert_eq!(mode(&folder), 0o700);
            assert_eq!(mode(&folder.join("fern.secret")), 0o600);
            assert_eq!(
                std::fs::read_to_string(folder.join("fern.secret")).unwrap(),
                SECRET
            );
            assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1);
        }
    }
}

#[test]
fn words_refuses_invalid_input_before_creating_a_file_or_sending_a_request() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    token(tokens, "demo", "admin", None);
    let api = StandIn::start(|req, _| made(req));
    let mut args = WORDS.to_vec();
    args.extend([SELECT, "--for", "5m"]);
    let refuse = |input: &str, cause: &str| {
        let out = issue(&api, tokens, &args, input);
        let (_, stderr) = text(&out);
        assert!(!out.status.success(), "{input}");
        assert!(stderr.contains(cause), "{stderr}");
        assert!(api.requests().is_empty());
        assert!(!tokens.join("connectors").exists());
    };
    let valid = selection("private-thread");
    let input = valid.to_string();
    for wrong in [
        String::new(),
        format!("{input} {{}}"),
        format!("{input} private-tail"),
        input.replace('{', r#"{"private-extra":null,"#),
        input.replace('{', r#"{"thread":"private-duplicate","#),
        input.replace("1700000000", r#""private-value""#),
        input.replace("1700000000", "-1"),
        input.replace(r#""private-thread""#, "null"),
        json!([
            "private-channel",
            "private-container",
            "private-kind",
            1700000000,
            "",
            "private-transport",
            1700007200
        ])
        .to_string(),
    ] {
        refuse(&wrong, "invalid trace_selection");
    }
    for key in valid.as_object().unwrap().keys() {
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove(key);
        refuse(&missing.to_string(), "invalid trace_selection");
    }
    for key in ["transport", "kind", "container", "channel"] {
        let mut empty = valid.clone();
        empty[key] = json!("");
        refuse(&empty.to_string(), "Only thread may be empty");
    }
    for (since, until) in [(2, 1), (1, 1), (1, 7202), (now() + 3600, now() + 3700)] {
        let mut invalid = valid.clone();
        invalid["since"] = json!(since);
        invalid["until"] = json!(until);
        refuse(&invalid.to_string(), "completed trace_selection window");
    }
    refuse(&format!("{input:8193}"), "8192 bytes");
}

#[test]
fn only_the_words_pair_takes_and_requires_a_selection() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    token(tokens, "demo", "admin", None);
    let api = StandIn::start(|req, _| made(req));
    let file = tokens.join("local.toml");
    let mut extra = WORDS.to_vec();
    extra.extend([SELECT, "--template", "board:read:all"]);
    for mut args in [
        WORDS.to_vec(),
        local_words(&file).to_vec(),
        vec![SELECT],
        vec![SELECT, "--template", "traces:words"],
        vec![SELECT, "--template=mcp:use", "--template=traces:shape"],
        extra,
    ] {
        args.extend(["--for", "10m", "--json"]);
        let out = issue(&api, tokens, &args, &selection("").to_string());
        assert!(!out.status.success());
        assert!(text(&out).1.contains("exactly mcp:use and traces:words"));
    }
    let mut args = WORDS.to_vec();
    args.extend([SELECT, "--for", "901s"]);
    let out = issue(&api, tokens, &args, &selection("").to_string());
    assert!(!out.status.success());
    assert!(text(&out).1.contains("--for 15m or less"));
    assert!(api.requests().is_empty());
    assert!(!tokens.join("connectors").exists());
}

#[test]
fn words_api_refusal_keeps_the_code_but_no_selector_secret_or_file() {
    for json in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path();
        token(tokens, "demo", "admin", None);
        let api = StandIn::start(|req, _| {
            (
                400,
                problem(
                    "bad_request",
                    &format!("{} {SECRET}", req.json()["trace_selection"]),
                ),
            )
        });
        let mut args = WORDS.to_vec();
        args.extend([SELECT, "--for", "1m"]);
        if json {
            args.push("--json");
        }
        let out = issue(
            &api,
            tokens,
            &args,
            &selection("private-thread").to_string(),
        );
        assert!(!out.status.success());
        assert!(text(&out).1.contains("bad_request"));
        assert_eq!(api.requests().len(), 1);
        assert_eq!(
            std::fs::read_dir(tokens.join("connectors"))
                .unwrap()
                .count(),
            0
        );
    }
}

#[test]
fn add_writes_the_secret_into_a_private_file_and_prints_no_part_of_it() {
    for json in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path();
        token(tokens, "demo", "admin", None);
        let api = StandIn::start(|req, _| made(req));
        let mut args = vec!["--epoch", "demo"];
        if json {
            args.push("--json");
        }
        args.extend(["connector", "add", "chat-a", "--for", "30d"]);
        let before = now();
        let out = cm(&api.url, tokens, &args);
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{stdout}{stderr}");
        assert!(!leaks(&stdout), "stdout holds the secret: {stdout}");
        assert!(!leaks(&stderr), "stderr holds the secret: {stderr}");

        let requests = api.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "PUT");
        assert_eq!(requests[0].path, "/v1/connectors/chat-a");
        assert!(
            requests[0]
                .header("authorization")
                .is_some_and(|h| h.starts_with("Bearer "))
        );
        let ends = requests[0].json()["ends"].as_u64().unwrap();
        assert_eq!(
            requests[0].json(),
            json!({"ends": ends,"scopes":scopes("chat")})
        );
        assert!((before + 30 * 86_400..=now() + 30 * 86_400).contains(&ends));

        let folder = tokens.join("connectors");
        let file = folder.join("chat-a.secret");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SECRET);
        assert_eq!(mode(&file), 0o600);
        assert_eq!(mode(&folder), 0o700);
        let files: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files, ["chat-a.secret"]);

        let shown = file.to_str().unwrap();
        if json {
            let answer: serde_json::Value = serde_json::from_str(&stdout).unwrap();
            assert_eq!(
                answer,
                json!({"connector": "chat-a", "made": 1_000, "ends": ends, "file": shown,"scopes":scopes("chat")})
            );
        } else {
            assert!(stdout.contains(shown), "{stdout}");
            assert!(stdout.contains("chat-a"), "{stdout}");
            assert!(stdout.contains(&ends.to_string()), "{stdout}");
        }
    }
}

#[test]
fn add_with_the_file_already_there_is_refused_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    token(tokens, "demo", "admin", None);
    let file = tokens.join("connectors/chat-a.secret");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "an earlier secret").unwrap();
    let api = StandIn::start(|req, _| made(req));
    let out = cm(
        &api.url,
        tokens,
        &[
            "--epoch",
            "demo",
            "connector",
            "add",
            "chat-a",
            "--for",
            "30d",
        ],
    );
    let (stdout, stderr) = text(&out);
    assert!(!out.status.success(), "{stdout}");
    assert!(stderr.contains("chat-a.secret already exists"), "{stderr}");
    assert!(api.requests().is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "an earlier secret");
}

#[test]
fn add_the_api_refuses_leaves_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    token(tokens, "demo", "admin", None);
    let api = StandIn::start(|_, _| {
        (
            409,
            problem(
                "connector_exists",
                "a connector of that name was made before",
            ),
        )
    });
    let out = cm(
        &api.url,
        tokens,
        &[
            "--epoch",
            "demo",
            "connector",
            "add",
            "chat-a",
            "--for",
            "30d",
        ],
    );
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(stderr.contains("connector_exists"), "{stderr}");
    assert_eq!(api.requests().len(), 1);
    let folder = tokens.join("connectors");
    let left: Vec<_> = std::fs::read_dir(&folder)
        .map(|entries| entries.map(|e| e.unwrap().file_name()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
}

fn revoked(name: &str) -> serde_json::Value {
    json!({"connector": name, "made": 1_000, "scopes":["mcp:use"],"ends": 9_000_000_000u64,
        "revoked": {"at": 2_000, "by": "admin", "reason": "rotated"}})
}

#[test]
fn revoke_revokes_the_connector_then_deletes_its_file() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    token(tokens, "demo", "admin", None);
    let file = tokens.join("connectors/chat-a.secret");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, SECRET).unwrap();
    let api = StandIn::start(|_, _| (200, revoked("chat-a").to_string()));
    let out = cm(
        &api.url,
        tokens,
        &[
            "--epoch",
            "demo",
            "connector",
            "revoke",
            "chat-a",
            "--reason",
            "rotated",
        ],
    );
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}{stderr}");
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/connectors/chat-a/revoke");
    assert_eq!(requests[0].json(), json!({"reason": "rotated"}));
    assert!(!file.exists());
    assert!(
        stdout.contains(&format!("deleted {}", file.display())),
        "{stdout}"
    );

    // Again, with no file left: revoked as it stands, and it says no file was there.
    let out = cm(
        &api.url,
        tokens,
        &[
            "--epoch",
            "demo",
            "--json",
            "connector",
            "revoke",
            "chat-a",
            "--reason",
            "rotated",
        ],
    );
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}{stderr}");
    let answer: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(answer["deleted"], json!(null));
    assert_eq!(answer["connector"], revoked("chat-a"));
}

/// A token folder with an admin token for `demo` and `chat-a`'s secret on file.
fn with_secret_on_file(tokens: &Path) -> std::path::PathBuf {
    token(tokens, "demo", "admin", None);
    let file = tokens.join("connectors/chat-a.secret");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, SECRET).unwrap();
    file
}

const REVOKE: [&str; 7] = [
    "--epoch",
    "demo",
    "connector",
    "revoke",
    "chat-a",
    "--reason",
    "rotated",
];

#[test]
fn a_refused_revoke_keeps_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    let file = with_secret_on_file(tokens);
    let api = StandIn::start(|_, _| {
        (
            404,
            problem("no_such_connector", "no connector of that name"),
        )
    });
    let out = cm(&api.url, tokens, &REVOKE);
    let (_, stderr) = text(&out);
    assert!(!out.status.success());
    assert!(stderr.contains("no_such_connector"), "{stderr}");
    let requests = api.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/v1/connectors/chat-a/revoke");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), SECRET);
}

#[test]
fn a_revoke_answered_without_this_connectors_revocation_keeps_the_file() {
    let standing = json!({"connector": "chat-a", "made": 1_000, "scopes":["mcp:use"],"ends": 9_000_000_000u64});
    for answer in [standing, revoked("chat-b")] {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path();
        let file = with_secret_on_file(tokens);
        let body = answer.to_string();
        let api = StandIn::start(move |_, _| (200, body.clone()));
        let out = cm(&api.url, tokens, &REVOKE);
        let (stdout, stderr) = text(&out);
        assert!(!out.status.success(), "{answer}: {stdout}");
        assert!(stderr.contains("the secret file is kept"), "{stderr}");
        assert_eq!(api.requests().len(), 1);
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SECRET, "{answer}");
    }
}

#[test]
fn revoke_deletes_the_file_by_the_spelling_the_api_answers_with() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    let file = with_secret_on_file(tokens);
    let api = StandIn::start(|_, _| (200, revoked("chat-a").to_string()));
    let out = cm(
        &api.url,
        tokens,
        &[
            "--epoch",
            "demo",
            "connector",
            "revoke",
            "Chat-A",
            "--reason",
            "rotated",
        ],
    );
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}{stderr}");
    assert!(!file.exists());
    assert!(
        stdout.contains(&format!("deleted {}", file.display())),
        "{stdout}"
    );
}

const ADD: [&str; 7] = [
    "--epoch",
    "demo",
    "connector",
    "add",
    "chat-a",
    "--for",
    "30d",
];

#[test]
fn add_makes_an_existing_folder_private_before_it_asks() {
    for before in [0o755, 0o500] {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path();
        token(tokens, "demo", "admin", None);
        let folder = tokens.join("connectors");
        std::fs::create_dir(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(before)).unwrap();
        let api = StandIn::start(|req, _| made(req));
        let out = cm(&api.url, tokens, &ADD);
        let (stdout, stderr) = text(&out);
        assert!(out.status.success(), "{before:o}: {stdout}{stderr}");
        assert_eq!(mode(&folder), 0o700, "{before:o}");
        let file = folder.join("chat-a.secret");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), SECRET);
        assert_eq!(mode(&file), 0o600);
    }
}

#[test]
fn add_where_no_file_can_be_made_is_refused_before_any_request() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    token(tokens, "demo", "admin", None);
    // A file where the folder goes: nothing can be made in it.
    std::fs::write(tokens.join("connectors"), "").unwrap();
    let api = StandIn::start(|req, _| made(req));
    let out = cm(&api.url, tokens, &ADD);
    assert!(!out.status.success());
    assert!(api.requests().is_empty());
}

#[test]
fn add_refuses_a_lifetime_of_none_or_less_before_any_request() {
    for by in ["--for=-1h", "--for=0d"] {
        let dir = tempfile::tempdir().unwrap();
        let tokens = dir.path();
        token(tokens, "demo", "admin", None);
        let api = StandIn::start(|req, _| made(req));
        let out = cm(
            &api.url,
            tokens,
            &["--epoch", "demo", "connector", "add", "chat-a", by],
        );
        let (_, stderr) = text(&out);
        assert!(!out.status.success(), "{by}");
        assert!(
            stderr.contains("not a length of time after now"),
            "{stderr}"
        );
        assert!(api.requests().is_empty(), "{by}");
    }
}

#[test]
fn list_shows_a_revoked_connector_with_its_reason() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    token(tokens, "demo", "admin", None);
    let answer = json!({"connectors": [
        {"connector": "chat-b", "made": 1_000,"scopes":["mcp:use"], "ends": 5_000},
        revoked("chat-a"),
    ]});
    let body = answer.to_string();
    let api = StandIn::start(move |_, _| (200, body.clone()));
    let out = cm(&api.url, tokens, &["--epoch", "demo", "connector", "list"]);
    let (stdout, stderr) = text(&out);
    assert!(out.status.success(), "{stdout}{stderr}");
    let requests = api.requests();
    assert_eq!(
        (requests[0].method.as_str(), requests[0].path.as_str()),
        ("GET", "/v1/connectors")
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "chat-b made 1000 ends 5000 standing  mcp:use",
            "chat-a made 1000 ends 9000000000 revoked at 2000 by admin: rotated  mcp:use",
        ]
    );
    let out = cm(
        &api.url,
        tokens,
        &["--epoch", "demo", "--json", "connector", "list"],
    );
    let shown: serde_json::Value = serde_json::from_str(&text(&out).0).unwrap();
    assert_eq!(shown, answer);
}

/// Every file under `dir`, by its path from `dir`, with its mode and bytes.
fn snapshot(dir: &Path) -> Vec<(String, u32, Vec<u8>)> {
    let mut all = vec![(String::new(), mode(dir), Vec::new())];
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if path.is_dir() {
            for (inner, mode, bytes) in snapshot(&path) {
                all.push((format!("{name}/{inner}"), mode, bytes));
            }
        } else {
            all.push((name, mode(&path), std::fs::read(&path).unwrap()));
        }
    }
    all
}

#[test]
fn renew_leaves_the_connectors_folder_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let tokens = dir.path();
    token(tokens, "demo", "read", None);
    let key = tokens.join("signing.pem");
    let k = key.to_str().unwrap();
    let folder = tokens.join("connectors");
    std::fs::create_dir(&folder).unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (name, text) in [("chat-a.secret", SECRET), ("chat-b.secret", "cmc_other")] {
        std::fs::write(folder.join(name), text).unwrap();
        std::fs::set_permissions(folder.join(name), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    let before = snapshot(&folder);
    let read = tokens.join("demo/@read.jwt");
    let read_before = std::fs::read(&read).unwrap();
    let out = cm(
        "http://127.0.0.1:1",
        tokens,
        &[
            "--epoch", "demo", "token", "renew", "--key", k, "--within", "6h",
        ],
    );
    assert!(out.status.success(), "{:?}", text(&out));
    assert_ne!(std::fs::read(&read).unwrap(), read_before, "renew ran");
    assert_eq!(snapshot(&folder), before);
}

#[test]
fn a_connector_can_request_only_board_or_explicitly_request_control() {
    for (selection, list) in [
        (
            vec!["--template", "mcp:use", "--template", "board:read:all"],
            json!(["board:read:all", "mcp:use"]),
        ),
        (vec!["--template", "chat_control"], scopes("chat_control")),
        (
            vec!["--template", "mcp:use", "--template", "traces:shape"],
            json!(["mcp:use", "traces:shape"]),
        ),
        (
            vec!["--template", "mcp:use", "--template", "traces:suggestions"],
            json!(["mcp:use", "traces:suggestions"]),
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        token(dir.path(), "demo", "admin", None);
        let api = StandIn::start(|req, _| made(req));
        let mut args = vec!["--epoch", "demo", "connector", "add", "desk", "--for", "1h"];
        args.extend(selection);
        let out = cm(&api.url, dir.path(), &args);
        assert!(out.status.success(), "{:?}", text(&out));
        let requests = api.requests();
        assert_eq!(requests.len(), 1);
        let body = requests[0].json();
        assert_eq!(body, json!({"ends": body["ends"], "scopes": list}));
    }
}
