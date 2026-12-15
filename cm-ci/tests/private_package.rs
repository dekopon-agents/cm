//! `cm-ci private-package` against a stand-in registry: one request per connection, each
//! answered by what it asks for and with which credentials.

#![allow(clippy::disallowed_methods)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const ACTOR: &str = "octo-bot";
const SECRET: &str = "ghp_not-a-real-token-but-never-print-it";
const LOGIN_PULL: &str = "pull-for-the-login";
const STRANGER_PULL: &str = "pull-for-a-stranger";

/// What a request asks the registry.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ask {
    LoginToken(String),
    StrangerToken(String),
    LoginRead(String, String),
    StrangerRead(String, String),
    Other,
}

#[derive(Debug, Clone)]
struct Request {
    ask: Ask,
    path: String,
    headers: Vec<(String, String)>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

enum Reply {
    Answer(u16, String),
    /// A 302 to this URL.
    Redirect(String),
    Close,
}

fn ok_token(token: &str) -> Reply {
    Reply::Answer(200, format!(r#"{{"token":"{token}"}}"#))
}

fn status(code: u16) -> Reply {
    Reply::Answer(code, r#"{"errors":[]}"#.to_owned())
}

fn basic(actor: &str, token: &str) -> String {
    use std::fmt::Write as _;
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = format!("{actor}:{token}").into_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    let mut header = String::new();
    write!(header, "Basic {out}").unwrap();
    header
}

fn classify(path: &str, headers: &[(String, String)]) -> Ask {
    let auth = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
        .map(|(_, v)| v.as_str());
    if let Some(scope) = path.strip_prefix("/token?scope=repository:") {
        let Some(package) = scope.strip_suffix(":pull") else {
            return Ask::Other;
        };
        return match auth {
            Some(auth) if auth == basic(ACTOR, SECRET) => Ask::LoginToken(package.to_owned()),
            None => Ask::StrangerToken(package.to_owned()),
            Some(_) => Ask::Other,
        };
    }
    if let Some(rest) = path.strip_prefix("/v2/")
        && let Some((package, tag)) = rest.rsplit_once("/manifests/")
    {
        let (package, tag) = (package.to_owned(), tag.to_owned());
        return match auth {
            Some(auth) if auth == format!("Bearer {LOGIN_PULL}") => Ask::LoginRead(package, tag),
            Some(auth) if auth == format!("Bearer {STRANGER_PULL}") => {
                Ask::StrangerRead(package, tag)
            }
            None => Ask::StrangerRead(package, tag),
            Some(_) => Ask::Other,
        };
    }
    Ask::Other
}

struct Registry {
    url: String,
    seen: Arc<Mutex<Vec<Request>>>,
}

impl Registry {
    /// Serves on 127.0.0.1:0; `answer` gives each request's reply, or `None` for the default:
    /// a private package with tag 0.4.1 and no 0.4.2.
    fn start(answer: impl Fn(&Ask) -> Option<Reply> + Send + 'static) -> Self {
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
                let path = first.split_whitespace().nth(1).unwrap_or("").to_owned();
                let mut headers = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() {
                        break;
                    }
                    let line = line.trim_end();
                    if line.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        headers.push((k.trim().to_owned(), v.trim().to_owned()));
                    }
                }
                let ask = classify(&path, &headers);
                kept.lock().unwrap().push(Request {
                    ask: ask.clone(),
                    path,
                    headers,
                });
                let reply = answer(&ask).unwrap_or_else(|| match &ask {
                    Ask::LoginToken(_) => ok_token(LOGIN_PULL),
                    Ask::StrangerToken(_) => status(401),
                    Ask::LoginRead(_, tag) if tag == "0.4.1" => status(200),
                    Ask::LoginRead(..) | Ask::StrangerRead(..) => status(404),
                    Ask::Other => status(400),
                });
                let (code, body, location) = match reply {
                    Reply::Answer(code, body) => (code, body, String::new()),
                    Reply::Redirect(to) => (302, String::new(), format!("location: {to}\r\n")),
                    Reply::Close => continue,
                };
                let head = format!(
                    "HTTP/1.1 {code} X\r\n{location}content-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
        });
        Self { url, seen }
    }

    fn asks(&self) -> Vec<Ask> {
        self.requests().into_iter().map(|r| r.ask).collect()
    }

    fn requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }
}

struct Run {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs `cm-ci` with the login set, and checks the token is printed nowhere.
fn cm_ci(url: &str, args: &[&str]) -> Run {
    let out = Command::new(env!("CARGO_BIN_EXE_cm-ci"))
        .env("GITHUB_ACTOR", ACTOR)
        .env("GH_TOKEN", SECRET)
        .arg("private-package")
        .args(["--registry", url])
        .args(args)
        .output()
        .unwrap();
    seen(out)
}

fn seen(out: Output) -> Run {
    let run = Run {
        code: out.status.code(),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    };
    for text in [&run.stdout, &run.stderr] {
        for secret in [SECRET, LOGIN_PULL, STRANGER_PULL] {
            assert!(!text.contains(secret), "printed {secret}: {text}");
        }
    }
    run
}

fn absent(url: &str, packages: &[&str]) -> Run {
    let mut args = vec![
        "--known-tag",
        "0.4.1",
        "--version",
        "0.4.2",
        "--expect",
        "absent",
    ];
    args.extend(packages);
    cm_ci(url, &args)
}

fn present(url: &str, packages: &[&str]) -> Run {
    let mut args = vec![
        "--known-tag",
        "0.4.1",
        "--version",
        "0.4.2",
        "--expect",
        "present",
    ];
    args.extend(packages);
    cm_ci(url, &args)
}

fn login_read(package: &str, tag: &str) -> Ask {
    Ask::LoginRead(package.to_owned(), tag.to_owned())
}

fn stranger_read(package: &str, tag: &str) -> Ask {
    Ask::StrangerRead(package.to_owned(), tag.to_owned())
}

#[test]
fn an_unused_version_of_a_private_package_passes() {
    let registry = Registry::start(|_| None);
    let run = absent(&registry.url, &["acme/widget"]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "acme/widget: 0.4.1 reads with the login, 0.4.2 is unused, and a stranger can't read 0.4.1\n"
    );
    assert_eq!(
        registry.asks(),
        [
            Ask::LoginToken("acme/widget".into()),
            login_read("acme/widget", "0.4.1"),
            login_read("acme/widget", "0.4.2"),
            Ask::StrangerToken("acme/widget".into()),
            stranger_read("acme/widget", "0.4.1"),
        ]
    );
    for request in registry.requests() {
        if request.path.starts_with("/v2/") {
            let accept = request.header("accept").unwrap();
            for kind in [
                "application/vnd.oci.image.index.v1+json",
                "application/vnd.oci.image.manifest.v1+json",
                "application/vnd.docker.distribution.manifest.v2+json",
            ] {
                assert!(accept.contains(kind), "{accept}");
            }
        }
    }
}

#[test]
fn a_published_version_of_a_private_package_passes_and_is_read_by_a_stranger_too() {
    let registry = Registry::start(|ask| match ask {
        Ask::LoginRead(_, _) => Some(status(200)),
        _ => None,
    });
    let run = present(&registry.url, &["acme/widget", "acme/charts/widget"]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    assert_eq!(
        run.stdout,
        "acme/widget: 0.4.1 and 0.4.2 read with the login, and a stranger can read neither\n\
         acme/charts/widget: 0.4.1 and 0.4.2 read with the login, and a stranger can read neither\n"
    );
    let asks = registry.asks();
    for package in ["acme/widget", "acme/charts/widget"] {
        for tag in ["0.4.1", "0.4.2"] {
            assert!(asks.contains(&stranger_read(package, tag)), "{asks:?}");
        }
    }
}

#[test]
fn the_known_tag_must_read_with_the_login() {
    for code in [404, 401] {
        let registry = Registry::start(move |ask| {
            (*ask == login_read("acme/widget", "0.4.1")).then(|| status(code))
        });
        let run = absent(&registry.url, &["acme/widget"]);
        assert_eq!(run.code, Some(1));
        assert!(
            run.stderr.contains(&format!(
                "acme/widget: reading 0.4.1 with the login: status {code}\n"
            )),
            "{}",
            run.stderr
        );
    }
}

#[test]
fn a_version_that_should_be_absent_but_is_there_says_to_cut_the_next_patch() {
    let registry =
        Registry::start(|ask| (*ask == login_read("acme/widget", "0.4.2")).then(|| status(200)));
    let run = absent(&registry.url, &["acme/widget"]);
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr.contains(
            "acme/widget: reading 0.4.2 with the login: status 200: already exists: cut the next patch version\n"
        ),
        "{}",
        run.stderr
    );
    assert!(run.stdout.is_empty());
}

#[test]
fn a_version_that_should_be_present_but_is_missing_fails() {
    let registry = Registry::start(|_| None);
    let run = present(&registry.url, &["acme/widget"]);
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr.contains(
            "acme/widget: reading 0.4.2 with the login: status 404: the version is not there\n"
        ),
        "{}",
        run.stderr
    );
}

#[test]
fn a_tag_a_stranger_can_read_means_the_package_is_public() {
    // Absent: the known tag. Present: the known tag, then the version.
    let cases: [(bool, &str); 3] = [(false, "0.4.1"), (true, "0.4.1"), (true, "0.4.2")];
    for (is_present, public) in cases {
        let registry = Registry::start(move |ask| match ask {
            Ask::LoginRead(..) if is_present => Some(status(200)),
            Ask::StrangerRead(_, tag) if tag == public => Some(status(200)),
            _ => None,
        });
        let run = if is_present {
            present(&registry.url, &["acme/widget"])
        } else {
            absent(&registry.url, &["acme/widget"])
        };
        assert_eq!(run.code, Some(1));
        assert!(
            run.stderr.contains(&format!(
                "acme/widget: reading {public} without a login: status 200: the package is public\n"
            )),
            "{}",
            run.stderr
        );
    }
}

#[test]
fn a_stranger_refused_a_pull_token_still_reads_without_one() {
    for code in [401, 403, 404] {
        let registry = Registry::start(move |ask| match ask {
            Ask::LoginRead(..) => Some(status(200)),
            Ask::StrangerToken(_) => Some(status(code)),
            Ask::StrangerRead(..) => Some(status(403)),
            _ => None,
        });
        let run = present(&registry.url, &["acme/widget"]);
        assert_eq!(run.code, Some(0), "{code}: {}", run.stderr);
        let reads: Vec<_> = registry
            .requests()
            .into_iter()
            .filter(|r| matches!(r.ask, Ask::StrangerRead(..)))
            .collect();
        assert_eq!(reads.len(), 2, "{code}");
        assert!(reads.iter().all(|r| r.header("authorization").is_none()));
    }
}

#[test]
fn a_stranger_given_a_pull_token_reads_with_it() {
    let registry = Registry::start(|ask| match ask {
        Ask::StrangerToken(_) => Some(ok_token(STRANGER_PULL)),
        Ask::StrangerRead(..) => Some(status(401)),
        _ => None,
    });
    let run = absent(&registry.url, &["acme/widget"]);
    assert_eq!(run.code, Some(0), "{}", run.stderr);
    let read = registry
        .requests()
        .into_iter()
        .find(|r| matches!(r.ask, Ask::StrangerRead(..)))
        .unwrap();
    assert_eq!(
        read.header("authorization"),
        Some(format!("Bearer {STRANGER_PULL}").as_str())
    );
}

#[test]
fn any_other_status_at_any_step_fails_naming_package_step_and_status() {
    let steps: [(Ask, &str); 6] = [
        (
            Ask::LoginToken("acme/widget".into()),
            "pull token with the login",
        ),
        (
            login_read("acme/widget", "0.4.1"),
            "reading 0.4.1 with the login",
        ),
        (
            login_read("acme/widget", "0.4.2"),
            "reading 0.4.2 with the login",
        ),
        (
            Ask::StrangerToken("acme/widget".into()),
            "pull token without a login",
        ),
        (
            stranger_read("acme/widget", "0.4.1"),
            "reading 0.4.1 without a login",
        ),
        (
            stranger_read("acme/widget", "0.4.2"),
            "reading 0.4.2 without a login",
        ),
    ];
    for (at, step) in &steps {
        for code in [500, 429, 302, 400] {
            let failing = at.clone();
            let registry = Registry::start(move |ask| match ask {
                _ if *ask == failing => Some(status(code)),
                Ask::LoginRead(..) => Some(status(200)),
                _ => None,
            });
            let run = present(&registry.url, &["acme/widget"]);
            assert_eq!(run.code, Some(1), "{step} {code}");
            assert!(
                run.stderr
                    .contains(&format!("acme/widget: {step}: status {code}\n")),
                "{step} {code}: {}",
                run.stderr
            );
        }
    }
    // A redirect is a status too: it is never followed, wherever it points.
    for (at, step) in steps {
        let elsewhere = Registry::start(|_| Some(status(200)));
        let (failing, to) = (at.clone(), elsewhere.url.clone());
        let registry = Registry::start(move |ask| match ask {
            _ if *ask == failing => Some(Reply::Redirect(format!(
                "{to}/v2/acme/widget/manifests/0.4.1"
            ))),
            Ask::LoginRead(..) => Some(status(200)),
            _ => None,
        });
        let run = present(&registry.url, &["acme/widget"]);
        assert_eq!(run.code, Some(1), "{step}");
        assert!(
            run.stderr
                .contains(&format!("acme/widget: {step}: status 302\n")),
            "{step}: {}",
            run.stderr
        );
        assert!(
            elsewhere.requests().is_empty(),
            "{step} followed the redirect"
        );
    }
    // The login refused, or no such package: the login token is a failure, not a private package.
    for code in [404, 401] {
        let registry =
            Registry::start(move |ask| matches!(ask, Ask::LoginToken(_)).then(|| status(code)));
        let run = absent(&registry.url, &["acme/widget"]);
        assert!(run.stderr.contains(&format!(
            "acme/widget: pull token with the login: status {code}\n"
        )));
    }
}

#[test]
fn a_pull_token_answer_without_a_token_fails_without_printing_it() {
    // Each body carries the secret, as an echoing proxy's might; `seen` checks it is never
    // printed. A bare JSON string is the one a decoder's own message would quote.
    let bodies = [
        (format!(r#""{SECRET}""#), "no string `token` in its JSON"),
        (
            format!(r#"{{"tok":"{SECRET}"}}"#),
            "no string `token` in its JSON",
        ),
        (
            format!(r#"{{"token":["{SECRET}"]}}"#),
            "no string `token` in its JSON",
        ),
        (
            format!(r#"{{"token":"{SECRET}""#),
            "the body is not JSON (Eof error at line 1 column",
        ),
        (
            format!(r#"{{"token":"{SECRET}"}} {SECRET}"#),
            "the body is not JSON (Syntax error at line 1 column",
        ),
    ];
    for (at, step) in [
        (
            Ask::LoginToken("acme/widget".into()),
            "pull token with the login",
        ),
        (
            Ask::StrangerToken("acme/widget".into()),
            "pull token without a login",
        ),
    ] {
        for (body, says) in &bodies {
            let (failing, body) = (at.clone(), body.clone());
            let registry = Registry::start(move |ask| {
                (*ask == failing).then(|| Reply::Answer(200, body.clone()))
            });
            let run = absent(&registry.url, &["acme/widget"]);
            assert_eq!(run.code, Some(1), "{step} {says}");
            assert!(
                run.stderr.contains(&format!(
                    "acme/widget: {step}: status 200 without a pull token: {says}"
                )),
                "{}",
                run.stderr
            );
        }
    }
}

#[test]
fn a_blank_pull_token_is_no_evidence_of_privacy() {
    for (at, step) in [
        (
            Ask::LoginToken("acme/widget".into()),
            "pull token with the login",
        ),
        (
            Ask::StrangerToken("acme/widget".into()),
            "pull token without a login",
        ),
    ] {
        for blank in ["", "  "] {
            let failing = at.clone();
            let registry = Registry::start(move |ask| (*ask == failing).then(|| ok_token(blank)));
            let run = absent(&registry.url, &["acme/widget"]);
            assert_eq!(run.code, Some(1), "{step} {blank:?}");
            assert!(
                run.stderr.contains(&format!(
                    "acme/widget: {step}: status 200 with a blank pull token\n"
                )),
                "{}",
                run.stderr
            );
            assert!(
                !registry
                    .asks()
                    .iter()
                    .any(|ask| matches!(ask, Ask::StrangerRead(..))),
                "{step}: a stranger read on after a blank token"
            );
        }
    }
}

#[test]
fn a_registry_that_cannot_be_reached_is_never_absent_or_private() {
    // A dropped connection where "absent" or "private" would otherwise be read.
    for at in [
        login_read("acme/widget", "0.4.2"),
        Ask::StrangerToken("acme/widget".into()),
        stranger_read("acme/widget", "0.4.1"),
    ] {
        let failing = at.clone();
        let registry = Registry::start(move |ask| (*ask == failing).then_some(Reply::Close));
        let run = absent(&registry.url, &["acme/widget"]);
        assert_eq!(run.code, Some(1), "{at:?}");
        assert!(run.stderr.contains("acme/widget: "), "{}", run.stderr);
        assert!(
            run.stderr.contains("could not reach the registry"),
            "{}",
            run.stderr
        );
        assert!(run.stdout.is_empty());
    }
    // Nothing listening at all.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let run = absent(&url, &["acme/widget"]);
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr
            .contains("acme/widget: pull token with the login: could not reach the registry"),
        "{}",
        run.stderr
    );
}

#[test]
fn every_package_is_checked_and_each_failure_named() {
    let registry = Registry::start(|ask| match ask {
        Ask::LoginRead(p, tag) if p == "acme/old" && tag == "0.4.2" => Some(status(200)),
        Ask::StrangerRead(p, _) if p == "acme/open" => Some(status(200)),
        _ => None,
    });
    let run = absent(&registry.url, &["acme/old", "acme/widget", "acme/open"]);
    assert_eq!(run.code, Some(1));
    assert!(
        run.stderr
            .contains("acme/old: reading 0.4.2 with the login: status 200: already exists")
    );
    assert!(
        run.stderr.contains(
            "acme/open: reading 0.4.1 without a login: status 200: the package is public"
        )
    );
    assert!(run.stderr.contains("cm-ci: 2 of 3 packages failed"));
    assert!(run.stdout.starts_with("acme/widget: "), "{}", run.stdout);
}

#[test]
fn the_login_comes_from_github_actor_and_gh_token() {
    let registry = Registry::start(|_| None);
    let run = absent(&registry.url, &["acme/widget"]);
    assert_eq!(run.code, Some(0));
    let token = registry
        .requests()
        .into_iter()
        .find(|r| matches!(r.ask, Ask::LoginToken(_)));
    assert!(
        token.is_some(),
        "the login token used Basic {ACTOR}:GH_TOKEN"
    );

    let registry = Registry::start(|_| None);
    let out = Command::new(env!("CARGO_BIN_EXE_cm-ci"))
        .env_remove("GITHUB_ACTOR")
        .env("GH_TOKEN", "")
        .args(["private-package", "--registry", &registry.url])
        .args([
            "--known-tag",
            "0.4.1",
            "--version",
            "0.4.2",
            "--expect",
            "absent",
            "acme/widget",
        ])
        .output()
        .unwrap();
    let run = seen(out);
    assert_eq!(run.code, Some(2));
    assert_eq!(
        run.stderr,
        "cm-ci: GITHUB_ACTOR is not set\ncm-ci: GH_TOKEN is not set\n"
    );
    assert!(registry.requests().is_empty());

    // A token that isn't Unicode is named as such, not as unset, and not printed.
    use std::os::unix::ffi::OsStrExt as _;
    let mut garbled = SECRET.as_bytes().to_vec();
    garbled.push(0xff);
    let out = Command::new(env!("CARGO_BIN_EXE_cm-ci"))
        .env("GITHUB_ACTOR", ACTOR)
        .env("GH_TOKEN", std::ffi::OsStr::from_bytes(&garbled))
        .args(["private-package", "--registry", &registry.url])
        .args([
            "--known-tag",
            "0.4.1",
            "--version",
            "0.4.2",
            "--expect",
            "absent",
            "acme/widget",
        ])
        .output()
        .unwrap();
    let run = seen(out);
    assert_eq!(run.code, Some(2));
    assert_eq!(run.stderr, "cm-ci: GH_TOKEN is not valid Unicode\n");
    assert!(registry.requests().is_empty());
}

#[test]
fn bad_arguments_are_all_named_before_any_request() {
    let registry = Registry::start(|_| None);
    let run = cm_ci(
        &registry.url,
        &[
            "--known-tag",
            "",
            "--version",
            "1/2",
            "--expect",
            "absent",
            "widget",
            "acme/widget",
            "Acme/x",
        ],
    );
    assert_eq!(run.code, Some(2));
    let lines: Vec<_> = run.stderr.lines().collect();
    assert_eq!(lines.len(), 4, "{}", run.stderr);
    for expected in [
        r#"package "widget""#,
        r#"package "Acme/x""#,
        r#"--known-tag """#,
        r#"--version "1/2""#,
    ] {
        assert!(run.stderr.contains(expected), "{expected}: {}", run.stderr);
    }
    assert!(registry.requests().is_empty());

    let run = cm_ci(
        "ftp://registry.example",
        &[
            "--known-tag",
            "a",
            "--version",
            "b",
            "--expect",
            "present",
            "a/b",
        ],
    );
    assert_eq!(run.code, Some(2));
    assert!(
        run.stderr
            .contains("--registry \"ftp://registry.example\" is not an http or https URL")
    );
}
