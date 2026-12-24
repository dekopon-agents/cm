//! `cm-ci crate-names` against a stand-in crates.io: one request per connection, each answered
//! by the crate it asks for.

#![allow(clippy::disallowed_methods)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::{Arc, Mutex};

enum Reply {
    Status(u16),
    /// The connection closes without an answer.
    Close,
}

struct Registry {
    url: String,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Registry {
    /// Serves on 127.0.0.1:0. `answer` gets the crate's name and how often it was asked before.
    /// Like crates.io, it answers 403 to a request without a User-Agent.
    fn start(answer: impl Fn(&str, usize) -> Reply + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::<String>::new()));
        let kept = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let head: Vec<String> = BufReader::new(stream.try_clone().unwrap())
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|line| !line.is_empty())
                    .collect();
                let Some(path) = head.first().and_then(|l| l.split_whitespace().nth(1)) else {
                    continue;
                };
                let named = head.iter().any(|line| {
                    line.split_once(':').is_some_and(|(name, value)| {
                        name.eq_ignore_ascii_case("user-agent") && !value.trim().is_empty()
                    })
                });
                let name = path.strip_prefix("/api/v1/crates/").unwrap_or(path);
                let before = {
                    let mut asked = kept.lock().unwrap();
                    let before = asked.iter().filter(|a| *a == name).count();
                    asked.push(name.to_owned());
                    before
                };
                let code = match answer(name, before) {
                    _ if !named => 403,
                    Reply::Status(code) => code,
                    Reply::Close => continue,
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {code} X\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
                );
            }
        });
        Self { url, asked }
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    file: PathBuf,
}

/// Runs `cm-ci crate-names` on a file that says `list`, without the login `private-package`
/// needs. `None` leaves the file out.
fn crate_names(url: &str, list: Option<&[u8]>) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("crates.txt");
    if let Some(list) = list {
        std::fs::write(&file, list).unwrap();
    }
    let out = Command::new(env!("CARGO_BIN_EXE_cm-ci"))
        .env_remove("GITHUB_ACTOR")
        .env_remove("GH_TOKEN")
        .args(["crate-names", "--registry", url])
        .arg(&file)
        .output()
        .unwrap();
    Run {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
        file,
    }
}

const OWNER_STEP: &str = "its owner publishes it once by hand, then adds its trusted publisher";
const NO_ANSWER: &str = "no answer from crates.io after 3 tries";

#[test]
fn a_list_whose_crates_all_exist_passes() {
    let registry = Registry::start(|_, _| Reply::Status(200));
    let run = crate_names(
        &registry.url,
        Some(b"# What a release publishes.\n\nacme-core\r\n  acme_cli  # the binary\nacme-sync"),
    );
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.stdout,
        format!("crates.io has every crate in {}: 3\n", run.file.display())
    );
    assert_eq!(run.stderr, "");
    assert_eq!(registry.asked(), ["acme-core", "acme_cli", "acme-sync"]);
}

#[test]
fn each_missing_crate_is_named_with_what_its_owner_does() {
    let registry = Registry::start(|name, _| {
        Reply::Status(if name.starts_with("acme-new") {
            404
        } else {
            200
        })
    });
    let run = crate_names(
        &registry.url,
        Some(b"acme-new-one\nacme-core\nacme-new-two\nacme-cli\n"),
    );
    assert_eq!(run.code, Some(1));
    assert_eq!(run.stdout, "");
    let named: Vec<_> = run
        .stderr
        .lines()
        .filter(|line| line.ends_with(": not on crates.io"))
        .collect();
    assert_eq!(
        named,
        [
            "acme-new-one: not on crates.io",
            "acme-new-two: not on crates.io"
        ]
    );
    assert!(run.stderr.contains(OWNER_STEP), "{}", run.stderr);
    assert!(!run.stderr.contains("no answer"), "{}", run.stderr);
    // A 404 is an answer: nothing is asked twice.
    assert_eq!(
        registry.asked(),
        ["acme-new-one", "acme-core", "acme-new-two", "acme-cli"]
    );
}

#[test]
fn a_crate_with_no_answer_is_not_called_missing_and_ends_the_asking() {
    let cases = [
        (Some(500), "status 500"),
        (Some(403), "status 403"),
        (Some(302), "status 302"),
        (None, "could not reach it: "),
    ];
    // At once: each one waits between its tries.
    std::thread::scope(|scope| {
        for (reply, why) in cases {
            scope.spawn(move || no_answer(reply, why));
        }
    });
}

fn no_answer(reply: Option<u16>, why: &str) {
    let registry = Registry::start(move |name, _| match (name, reply) {
        ("acme-core", Some(code)) => Reply::Status(code),
        ("acme-core", None) => Reply::Close,
        _ => Reply::Status(200),
    });
    let run = crate_names(
        &registry.url,
        Some(b"acme-cli\nacme-core\nacme-a\nacme-b\n"),
    );
    assert_eq!(run.code, Some(1), "{why}");
    let expected = format!("acme-core: {NO_ANSWER}: {why}");
    assert!(run.stderr.contains(&expected), "{}", run.stderr);
    assert!(
        run.stderr.contains("Names after it, not asked: 2."),
        "{}",
        run.stderr
    );
    assert!(!run.stderr.contains("not on crates.io"), "{}", run.stderr);
    assert!(!run.stderr.contains(OWNER_STEP), "{}", run.stderr);
    assert_eq!(
        registry.asked(),
        ["acme-cli", "acme-core", "acme-core", "acme-core"]
    );
}

#[test]
fn a_crate_found_missing_before_the_answers_stop_is_still_named() {
    let registry =
        Registry::start(|name, _| Reply::Status(if name == "acme-new" { 404 } else { 503 }));
    let run = crate_names(&registry.url, Some(b"acme-new\nacme-core\n"));
    assert_eq!(run.code, Some(1));
    for expected in [
        "acme-new: not on crates.io\n",
        OWNER_STEP,
        &format!("acme-core: {NO_ANSWER}: status 503"),
    ] {
        assert!(run.stderr.contains(expected), "{}", run.stderr);
    }
}

#[test]
fn an_answer_on_the_last_try_counts() {
    let registry = Registry::start(|_, before| match before {
        0 => Reply::Close,
        1 => Reply::Status(502),
        _ => Reply::Status(200),
    });
    let run = crate_names(&registry.url, Some(b"acme-core\n"));
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(registry.asked().len(), 3);
}

#[test]
fn a_file_that_is_no_list_of_names_is_refused_before_anything_is_asked() {
    let cases: [(Option<&[u8]>, &[&str]); 5] = [
        (None, &["could not read it: "]),
        (Some(b"acme-\xff\n"), &["could not read it: "]),
        (Some(b""), &["no crate names in it"]),
        (Some(b"# none yet\n\n"), &["no crate names in it"]),
        (
            Some(b"acme-core 1.2.3\nacme-cli\nacme/sync?x\n"),
            &[
                "line 1: \"acme-core 1.2.3\" is not a crate name",
                "line 3: \"acme/sync?x\" is not a crate name",
            ],
        ),
    ];
    for (list, problems) in cases {
        let registry = Registry::start(|_, _| Reply::Status(200));
        let run = crate_names(&registry.url, list);
        assert_eq!(run.code, Some(2), "{}", run.stderr);
        assert_eq!(run.stdout, "");
        assert_eq!(run.stderr.lines().count(), problems.len());
        for problem in problems {
            let expected = format!("cm-ci: {}: {problem}", run.file.display());
            assert!(run.stderr.contains(&expected), "{}", run.stderr);
        }
        assert_eq!(registry.asked(), [""; 0]);
    }
}
