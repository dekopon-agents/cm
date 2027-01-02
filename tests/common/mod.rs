//! A stand-in for the API inside the test: it answers with the shapes the vendored
//! document gives, and keeps every request it was sent.

#![allow(dead_code)]

pub mod quota;
pub mod telemetry;

use std::collections::BTreeMap;
use std::fs::Permissions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, PoisonError, Weak, mpsc};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Request {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn claims(&self) -> serde_json::Value {
        use base64::Engine;
        let part = self
            .header("authorization")
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap()
            .split('.')
            .nth(1)
            .unwrap();
        let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(part)
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// Check successful signed calls against the same permissions as the service.
    fn check_grant(&self, body: &[u8], holders: &mut BTreeMap<String, String>) {
        let path = self.path.split('?').next().unwrap();
        if !path.starts_with("/v1/") {
            return;
        }
        let route = format!("{} {path}", self.method);
        let grants = grants();
        let Some((_, rule)) =
            grants["operations"]
                .as_object()
                .unwrap()
                .iter()
                .find(|(pattern, _)| {
                    let mut actual = route.split('/');
                    pattern.split('/').all(|segment| {
                        actual
                            .next()
                            .is_some_and(|part| segment == part || segment.starts_with('{'))
                    }) && actual.next().is_none()
                })
        else {
            return;
        };
        assert!(
            self.header("authorization").is_some(),
            "missing grant for {route}"
        );
        let claims = self.claims();
        let list = claims["scopes"].as_array().unwrap();
        if let Some((epoch, tail)) = path.split_once("/lanes/")
            && (tail.ends_with("/claims") || tail.ends_with("/claims/parts"))
            && let Ok(reply) = serde_json::from_slice::<serde_json::Value>(body)
            && let Some(id) = reply["claim"].as_str()
        {
            holders.insert(
                format!("{epoch}/claims/{id}"),
                tail.split('/').next().unwrap().to_owned(),
            );
        }
        if let Some((claim, "result" | "asks")) = path.rsplit_once('/')
            && let Some(lane) = holders.get(claim)
        {
            assert!(
                claims["lane"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(lane)),
                "{route} belongs to {lane}, sent with {claims}"
            );
        }
        assert!(
            rule["any_of"]
                .as_array()
                .unwrap()
                .iter()
                .any(|scope| list.contains(scope)),
            "{route} with {claims}"
        );
        assert!(claims.get("scope").is_none());
        assert!(!claims["sub"].as_str().unwrap().is_empty());
        if let Some(epoch) = claims["epoch"].as_str()
            && let Some(path) = path.strip_prefix("/v1/epochs/")
        {
            assert!(
                epoch.eq_ignore_ascii_case(path.split('/').next().unwrap()),
                "{route} with {claims}"
            );
        }
        if let Some((_, tail)) = path.split_once("/lanes/") {
            if let Some(lane) = claims["lane"].as_str() {
                assert!(
                    lane.eq_ignore_ascii_case(tail.split('/').next().unwrap()),
                    "{route} with {claims}"
                );
            } else if path.ends_with("/starts") {
                assert_eq!(claims["sub"], "run");
            }
        }
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

pub struct StandIn {
    pub url: String,
    pub seen: Arc<Mutex<Vec<Request>>>,
    pub(super) listener: Weak<TcpListener>,
    quota: Arc<Mutex<Option<quota::Handler>>>,
    held: Arc<Mutex<Vec<Held>>>,
    server: Server,
}

struct Server {
    state: Arc<Mutex<ServerState>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

enum ServerState {
    Running,
    Accept(Arc<TcpListener>),
    Transfer(Arc<TcpStream>),
    Stopped,
}

impl ServerState {
    // Publish the socket before blocking, or exit if drop won the race.
    fn enter(self, state: &Mutex<Self>) -> bool {
        let mut current = state.lock().unwrap();
        if matches!(*current, Self::Stopped) {
            return false;
        }
        *current = self;
        true
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let state = std::mem::replace(&mut *self.state.lock().unwrap(), ServerState::Stopped);
        match state {
            ServerState::Accept(listener) => {
                // Keep the port ours through the wakeup, even if a real client arrived first.
                TcpStream::connect_timeout(&listener.local_addr().unwrap(), Duration::from_secs(5))
                    .unwrap();
            }
            ServerState::Transfer(stream) => {
                if let Err(error) = stream.shutdown(Shutdown::Both)
                    && error.kind() != std::io::ErrorKind::NotConnected
                {
                    panic!("stopping request: {error}");
                }
            }
            ServerState::Running | ServerState::Stopped => {}
        }
        if let Err(panic) = self.thread.take().unwrap().join()
            && !std::thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

/// An answer `StandIn::hold` keeps back.
struct Held {
    which: Box<dyn Fn(&Request) -> bool + Send>,
    body_only: bool,
    /// How many requests `which` picks are answered first.
    before: usize,
    release: mpsc::Receiver<()>,
}

pub enum Reply<B> {
    Answer(u16, B),
    /// Already encoded, so a test can cut the stream short with a correct Content-Length.
    Gzip(u16, Vec<u8>),
    Redirect(u16, String),
    /// Close after sending headers that promise a body.
    Truncated,
    Disconnect,
    Stop,
}

pub fn gzip(body: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    flate2::read::GzEncoder::new(body.as_bytes(), flate2::Compression::fast())
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

impl<B> From<(u16, B)> for Reply<B> {
    fn from((status, body): (u16, B)) -> Self {
        Self::Answer(status, body)
    }
}

impl StandIn {
    /// Serves on 127.0.0.1:0, answering each request with `answer`.
    pub fn start<B: Into<Vec<u8>>>(
        answer: impl Fn(&Request, usize) -> (u16, B) + Send + 'static,
    ) -> Self {
        Self::start_with(move |req, n| answer(req, n).into())
    }

    pub fn start_with<B: Into<Vec<u8>>>(
        answer: impl Fn(&Request, usize) -> Reply<B> + Send + 'static,
    ) -> Self {
        Self::start_at("127.0.0.1:0", answer)
    }

    /// As `start_with`, on `address`.
    pub fn start_at<B: Into<Vec<u8>>>(
        address: &str,
        answer: impl Fn(&Request, usize) -> Reply<B> + Send + 'static,
    ) -> Self {
        let socket = Arc::new(TcpListener::bind(address).unwrap());
        let listener = Arc::downgrade(&socket);
        let url = format!("http://{}", socket.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let kept = seen.clone();
        let held = Arc::new(Mutex::new(Vec::<Held>::new()));
        let holding = held.clone();
        let quota = Arc::new(Mutex::new(None::<quota::Handler>));
        let handler = quota.clone();
        let mut operations = 0;
        let mut admissions = 0;
        let mut holders = BTreeMap::new();
        let state = Arc::new(Mutex::new(ServerState::Running));
        let shared = state.clone();
        let thread = std::thread::spawn(move || {
            use ServerState::*;
            // Drop the listener before the captured answer, which can signal server exit.
            let listener = socket;
            while Accept(listener.clone()).enter(&shared) {
                let (stream, _) = listener.accept().unwrap();
                let stream = Arc::new(stream);
                if !Transfer(stream.clone()).enter(&shared) {
                    return;
                }
                let mut reader = BufReader::new(&*stream);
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
                let read = reader.read_exact(&mut body);
                if !Running.enter(&shared) {
                    return;
                }
                read.unwrap();
                let request = Request {
                    method,
                    path,
                    headers,
                    body,
                };

                kept.lock().unwrap().push(request.clone());
                let reply = if request.quota_read()
                    && let Some(route) = handler.lock().unwrap().as_ref()
                {
                    let (status, body) = route(&request, admissions);
                    admissions += usize::from(request.method == "POST");
                    Reply::Answer(status, body.into_bytes())
                } else {
                    let n = operations;
                    operations += 1;
                    match answer(&request, n) {
                        Reply::Answer(status, body) => Reply::Answer(status, body.into()),
                        Reply::Gzip(status, body) => Reply::Gzip(status, body),
                        Reply::Redirect(status, to) => Reply::Redirect(status, to),
                        Reply::Truncated => Reply::Truncated,
                        Reply::Disconnect => Reply::Disconnect,
                        Reply::Stop => Reply::Stop,
                    }
                };
                let (status, body, extra) = match reply {
                    Reply::Answer(status, body) => (status, body, String::new()),
                    Reply::Gzip(status, body) => {
                        (status, body, "content-encoding: gzip\r\n".into())
                    }
                    Reply::Redirect(status, to) => {
                        (status, Vec::new(), format!("location: {to}\r\n"))
                    }
                    Reply::Truncated => {
                        (&*stream)
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nshort")
                            .unwrap();
                        continue;
                    }
                    Reply::Disconnect => continue,
                    Reply::Stop => return,
                };
                if (200..300).contains(&status) {
                    request.check_grant(&body, &mut holders);
                }
                let mut head = format!(
                    "HTTP/1.1 {status} X\r\n{extra}content-type: application/json; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let send = move |stream: Arc<TcpStream>, head: String| {
                    let mut stream = &*stream;
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(&body);
                };
                let mut holding = holding.lock().unwrap();
                if let Some(i) = holding.iter().position(|held| (held.which)(&request)) {
                    if holding[i].before == 0 {
                        // Keep accepting requests while the test holds this reply.
                        let held = holding.remove(i);
                        if held.body_only {
                            (&*stream).write_all(head.as_bytes()).unwrap();
                            head.clear();
                        }
                        std::thread::spawn(move || {
                            let _ = held.release.recv_timeout(Duration::from_secs(50));
                            send(stream, head);
                        });
                        continue;
                    }
                    holding[i].before -= 1;
                }
                if Transfer(stream.clone()).enter(&shared) {
                    send(stream, head);
                }
            }
        });
        Self {
            url,
            seen,
            listener,
            held,
            quota,
            server: Server {
                state,
                thread: Some(thread),
            },
        }
    }

    /// Keeps back the answer to the `nth` request, from 1, that `which` picks, until the
    /// sender is used or dropped. The first matching hold takes each request.
    pub fn hold(
        &self,
        nth: usize,
        which: impl Fn(&Request) -> bool + Send + 'static,
    ) -> mpsc::Sender<()> {
        self.hold_reply(nth, which, false)
    }

    pub fn hold_reply(
        &self,
        nth: usize,
        which: impl Fn(&Request) -> bool + Send + 'static,
        body_only: bool,
    ) -> mpsc::Sender<()> {
        let (sender, release) = mpsc::channel();
        self.held.lock().unwrap().push(Held {
            which: Box::new(which),
            body_only,
            before: nth - 1,
            release,
        });
        sender
    }

    pub fn requests(&self) -> Vec<Request> {
        self.seen.lock().unwrap().clone()
    }

    /// The start, claim and report sequence apart from independent spend delivery and what the
    /// loop says of itself.
    pub fn workflow(&self) -> Vec<Request> {
        self.other_requests()
            .into_iter()
            .filter(|r| !r.path.ends_with("/runs") && !r.path.ends_with("/loop"))
            .collect()
    }

    /// Every request but a read.
    pub fn writes(&self) -> Vec<Request> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|r| r.method != "GET" && !r.quota_read())
            .cloned()
            .collect()
    }
}

/// Whether `text` is an id as the API takes one.
fn is_id(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.~-".contains(c))
}

/// One epoch's run store. Totals cover the selection before pagination. A run whose card or
/// stage is no id is refused, and so is another body under a stored run's id.
#[derive(Default)]
pub struct RunStore(std::cell::RefCell<std::collections::BTreeMap<String, serde_json::Value>>);

impl RunStore {
    pub fn answer(&self, req: &Request) -> (u16, String) {
        use serde_json::json;
        if req.method == "POST" {
            let run = req.json();
            for field in ["card", "stage"] {
                let name = run[field].as_str().unwrap();
                if !is_id(name) {
                    let why = format!("{field} {name:?} is not an id");
                    return (400, problem("invalid", &why));
                }
            }
            let id = run["id"].as_str().unwrap().to_owned();
            let mut runs = self.0.borrow_mut();
            if *runs.entry(id.clone()).or_insert_with(|| run.clone()) != run {
                return (409, problem("run_exists", "another run has this id"));
            }
            return (200, json!({"id":id}).to_string());
        }
        assert_eq!(req.method, "GET");
        let mut since = 0;
        let mut after = 0;
        let mut limit = 32;
        if let Some((_, query)) = req.path.split_once('?') {
            for pair in query.split('&') {
                let (key, value) = pair.split_once('=').unwrap();
                match key {
                    "since" => since = value.parse().unwrap(),
                    "after" => after = value.parse().unwrap(),
                    "limit" => limit = value.parse().unwrap(),
                    _ => panic!("unexpected runs query: {pair}"),
                }
            }
        }
        let rows = self.0.borrow();
        let mut runs: Vec<_> = rows
            .values()
            .filter(|r| r["ended"].as_u64().unwrap() >= since)
            .collect();
        runs.sort_by_key(|r| r["ended"].as_u64().unwrap());
        let mut stages = json!({});
        for run in &runs {
            let stage = &mut stages[run["stage"].as_str().unwrap()];
            stage["runs"] = json!(stage["runs"].as_u64().unwrap_or_default() + 1);
            if let Some(cost) = run["cost_usd"].as_f64() {
                stage["cost_usd"] = json!(stage["cost_usd"].as_f64().unwrap_or_default() + cost);
            }
        }
        let end = runs.len().min(after + limit);
        let mut page = json!({"runs":runs[after..end],"by_stage":stages,"by_model":{}});
        if end < runs.len() {
            page["next"] = json!(end.to_string());
        }
        (200, page.to_string())
    }
}

/// What the API answers a call whose token has run out.
pub fn run_out(req: &Request) -> Option<(u16, String)> {
    use base64::Engine;
    let token = req.header("authorization")?.strip_prefix("Bearer ")?;
    let body = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(token.split('.').nth(1).unwrap())
        .unwrap();
    let claims: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let now = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    (claims["exp"].as_u64().unwrap() <= now)
        .then(|| (401, problem("token_expired", "the token has expired")))
}

pub fn problem(code: &str, sentence: &str) -> String {
    serde_json::json!({"code": code, "sentence": sentence}).to_string()
}

/// A lane's queue, as `get_queue` answers it, whose `cards` can all be claimed.
pub fn queue(lane: &str, cards: &[&str]) -> String {
    let rows = cards.iter().zip(1..).map(|(card, position)| {
        serde_json::json!({"position": position, "card": card, "claimable": true,
            "seat": {"band": "work", "position": position}})
    });
    let rows: Vec<_> = rows.collect();
    serde_json::json!({"lane": lane, "cards": rows}).to_string()
}

/// An epoch's board with no cards, as `get_board` answers it.
pub fn empty_board() -> String {
    let line = serde_json::json!({"input_tokens": 0, "cached_input_tokens": 0, "output_tokens": 0, "unknown": 0});
    serde_json::json!({"cards": [], "lanes": [], "forces": 0, "preflight_rejections": 0,
        "costs": {"work": line, "gate": line, "preflight": line, "triage": line, "waste": line}})
    .to_string()
}

/// Whether `req` reads an epoch's board.
pub fn board_read(req: &Request) -> bool {
    req.method == "GET"
        && req
            .path
            .split('?')
            .next()
            .is_some_and(|p| p.ends_with("/board"))
}

/// Whether `req` reads an epoch's events.
pub fn events_read(req: &Request) -> bool {
    req.method == "GET"
        && req
            .path
            .split('?')
            .next()
            .is_some_and(|p| p.ends_with("/events"))
}

/// The answer to a read of an epoch's events or board, for an epoch with no history and no
/// cards; `None` for any other call.
pub fn no_history(req: &Request) -> Option<(u16, String)> {
    if events_read(req) {
        let page = serde_json::json!({"lineage": "l-1", "page": "all", "entries": []});
        return Some((200, page.to_string()));
    }
    board_read(req).then(|| (200, empty_board()))
}

/// The card creations the stand-in was sent: what `card create` registered.
pub fn creations(api: &StandIn) -> Vec<Request> {
    api.requests()
        .into_iter()
        .filter(|r| r.method == "PUT" && r.path.contains("/cards/"))
        .collect()
}

pub const HEALTH: &str = r#"{"version":"0.1.0","schema":1,"open":[],"min_client":"0.20.0"}"#;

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

/// The start of a stand-in `gh` for cm's pull-request calls, which are REST. It names the one it
/// was given in `$call`: `list`, `read`, `open` or `edit`, with the pull request in `$number`,
/// and `other` for the rest. Only the exact arguments count, so a title or body among them is
/// no such call; what `open` and `edit` got on standard input is in `$0.<call>`. The
/// repository's default branch is `trunk`, and the `gh pr` commands that ask GraphQL are refused.
///
/// `pull <number> <head> <OPEN|CLOSED|MERGED>` prints a pull request as REST does, from
/// `$branch`, with `$title`, `$body` and the head's repository `$from` as JSON.
pub const REST: &str = r#"
number= call=other
case "$*" in
"api repos/"*"/pulls --method GET --hostname "*" -f head="*":"*" -f state=all -f per_page=100") call=list ;;
"api repos/"*"/pulls --method POST --hostname "*" --input -") call=open ;;
"api repos/"*"/pulls/"*" --method PATCH --hostname "*" --input -") call=edit number=${2##*/} ;;
"api repos/"*"/pulls/"*" --method GET --hostname "*) call=read number=${2##*/} ;;
"api repos/"*" --method GET --hostname "*) echo '{"default_branch":"trunk"}'; exit 0 ;;
"pr list "*|"pr view "*|"pr create "*|"pr edit "*) echo 'HTTP 403: GraphQL is refused' >&2; exit 1 ;;
esac
case $call in open|edit) cat > "$0.$call" ;; esac
branch=$(git branch --show-current) from='{"full_name":"o/r"}' title='"old"' body='"old"'
pull() {
  case $3 in
  OPEN) set -- "$1" "$2" open null ;;
  CLOSED) set -- "$1" "$2" closed null ;;
  MERGED) set -- "$1" "$2" closed '"2026-01-02T03:04:05Z"' ;;
  esac
  printf '{"number":%s,"html_url":"https://forge.example.invalid/o/r/pull/%s","state":"%s","merged_at":%s,' "$1" "$1" "$3" "$4"
  printf '"title":%s,"body":%s,"head":{"ref":"%s","sha":"%s","repo":%s},' "$title" "$body" "$branch" "$2" "$from"
  printf '"base":{"ref":"trunk","repo":{"full_name":"o/r"}}}\n'
}
"#;

/// The rest of a stand-in `gh`, after [`REST`], for a branch with no pull request: it opens
/// number 1, and reads it back open at the worktree's `HEAD`.
pub const OPENS_ONE: &str = r#"case $call in
list) echo '[]' ;;
open|read) pull 1 "$(git rev-parse HEAD)" OPEN ;;
*) exit 1 ;;
esac"#;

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

pub fn sha256(text: &str) -> String {
    use sha2::{Digest, Sha256};

    let digest = Sha256::digest(text);
    digest.iter().map(|b| format!("{b:02x}")).collect()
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

/// A folder made once and written out for each test that wants its own. It is held in memory: a
/// `TempDir` in a static is never dropped, so it would be left behind. Nothing in it is run, or
/// the write could fail that run as `executable` says.
pub struct Snapshot {
    made: PathBuf,
    entries: Vec<(PathBuf, u32, Option<Vec<u8>>)>,
}

impl Snapshot {
    /// What `make` leaves in the empty folder it is given.
    pub fn of(make: impl FnOnce(&Path)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        make(dir.path());
        let mut entries = Vec::new();
        keep(dir.path(), Path::new(""), &mut entries);
        Self {
            made: dir.path().to_owned(),
            entries,
        }
    }

    /// Writes the folder's contents into `to`. A Git `config` that names the folder it was made
    /// in, as a clone names its origin, names `to` instead.
    pub fn write(&self, to: &Path) {
        for (path, mode, bytes) in &self.entries {
            let path = to.join(path);
            let Some(bytes) = bytes else {
                match std::fs::create_dir(&path) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("making {path:?}: {e}"),
                }
                std::fs::set_permissions(&path, Permissions::from_mode(*mode)).unwrap();
                continue;
            };
            if path.ends_with("config") {
                let text = std::str::from_utf8(bytes).unwrap();
                let text = text.replace(self.made.to_str().unwrap(), to.to_str().unwrap());
                std::fs::write(&path, text).unwrap();
            } else {
                std::fs::write(&path, bytes).unwrap();
            }
            std::fs::set_permissions(&path, Permissions::from_mode(*mode)).unwrap();
        }
    }
}

/// Adds what the folder `under` holds, itself in `root`, each folder before what is in it.
fn keep(root: &Path, under: &Path, entries: &mut Vec<(PathBuf, u32, Option<Vec<u8>>)>) {
    for entry in std::fs::read_dir(root.join(under)).unwrap() {
        let entry = entry.unwrap();
        let path = under.join(entry.file_name());
        let mode = entry.metadata().unwrap().permissions().mode() & 0o777;
        if entry.file_type().unwrap().is_dir() {
            entries.push((path.clone(), mode, None));
            keep(root, &path, entries);
        } else {
            let bytes = std::fs::read(entry.path()).unwrap();
            entries.push((path, mode, Some(bytes)));
        }
    }
}

/// Compare a refused checkout byte for byte, allowing Git to fetch from origin.
pub fn unchanged_checkout(work: &Path) -> impl FnOnce() + '_ {
    let snapshot = move || {
        let mut files = Vec::new();
        keep(work, Path::new(""), &mut files);
        files.retain(|(path, _, _)| {
            ![
                ".git/objects",
                ".git/FETCH_HEAD",
                ".git/refs/cm",
                ".git/refs/remotes",
                ".git/logs/refs/remotes",
            ]
            .iter()
            .any(|skip| path.starts_with(skip))
        });
        files.sort();
        files
    };
    let before = snapshot();
    let head = sh(work, &["rev-parse", "HEAD"]);
    let stashes = sh(work, &["stash", "list"]);
    move || {
        assert_eq!(sh(work, &["rev-parse", "HEAD"]), head);
        assert_eq!(sh(work, &["stash", "list"]), stashes);
        let after = snapshot();
        for (old, new) in before.iter().zip(&after) {
            assert_eq!(old.0, new.0);
            assert!(old == new, "changed {:?}", old.0);
        }
        assert_eq!(before.len(), after.len());
    }
}

/// Sends every GitHub address Git meets under `home` to the folder `github`, so no test asks
/// the real one, and puts the bare repository `origin` there as `name`.
pub fn github(home: &Path, github: &Path, name: &str, origin: &Path) {
    let rule = format!(
        "[url \"{}/\"]\n\tinsteadOf = git@github.com:\n",
        github.display()
    );
    std::fs::write(home.join(".gitconfig"), rule).unwrap();
    let link = github.join(format!("{name}.git"));
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(origin, link).unwrap();
}

/// A checkout with a bare `origin`, `files` committed and pushed to main. Git makes it once for
/// each set of `files` in a test binary, and each test has its own copy.
pub fn repository(dir: &Path, files: &[(&str, &str)]) -> PathBuf {
    type Files = Vec<(String, String)>;
    static MADE: Mutex<BTreeMap<Files, Arc<Snapshot>>> = Mutex::new(BTreeMap::new());
    let key = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), (*text).to_owned()))
        .collect();
    let made = MADE
        .lock()
        // A panic while one was made put nothing in the map: that test failed, and this one
        // makes its own.
        .unwrap_or_else(PoisonError::into_inner)
        .entry(key)
        .or_insert_with(|| Arc::new(Snapshot::of(|dir| make_repository(dir, files))))
        .clone();
    std::fs::create_dir_all(dir).unwrap();
    made.write(dir);
    dir.join("work")
}

fn make_repository(dir: &Path, files: &[(&str, &str)]) {
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    sh(dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
    sh(&work, &["init", "-q", "-b", "main"]);
    // Git's upkeep goes on after the commit or push that starts it, and its short-lived files
    // could go away while `keep` reads the folder.
    for repository in [&dir.join("origin.git"), &work] {
        sh(repository, &["config", "maintenance.auto", "false"]);
    }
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

pub fn template(slot: &str) -> &str {
    match slot {
        "read" => "reader",
        "work" => "builder",
        "run" => "loop",
        "admin" => "owner",
        "plan" => "editor",
        "label" => "judge",
        "operate" => "operator",
        "adjudicate" => "adjudicator",
        "admit" => "quota:admit:epoch",
        name => name,
    }
}

pub fn grants() -> &'static serde_json::Value {
    static DATA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
    let data = DATA
        .get_or_init(|| serde_json::from_str(include_str!("../../openapi/cm-api.json")).unwrap());
    &data["x-cm-grants"]
}

pub fn scopes(slot: &str) -> serde_json::Value {
    let name = template(slot);
    if name.contains(':') {
        serde_json::json!([name])
    } else {
        grants()["templates"][name].clone()
    }
}

pub fn filename(name: &str) -> String {
    let prefix = if template(name) != name || name == "supervisor" {
        "@"
    } else {
        ""
    };
    format!("demo/{prefix}{name}.jwt")
}

/// Mints a token with a fresh key into `tokens`.
pub fn token(tokens: &Path, epoch: &str, scope: &str, lane: Option<&str>) {
    token_for(tokens, epoch, scope, lane, "1h");
}

/// `token`, good for `time`: one in the past makes a token that has run out.
pub fn token_for(tokens: &Path, epoch: &str, scope: &str, lane: Option<&str>, time: &str) {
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
        "--template",
        template(scope),
        "--for",
        time,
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

/// Read through the public command in a new process. Every private start
/// reconciles to exactly one row, and every receipt to a finished row.
pub fn attempts(state: &Path) -> Vec<serde_json::Value> {
    use std::collections::BTreeSet;
    use std::os::unix::fs::PermissionsExt;
    let out = cm_command()
        .env("XDG_STATE_HOME", state)
        .args(["spend", "attempts", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", text(&out));
    let rows: Vec<serde_json::Value> = serde_json::from_slice(&out.stdout).unwrap();
    let dir = state.join("cm/attempts");
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o077, 0);
    let mut files = BTreeSet::new();
    for file in std::fs::read_dir(dir).unwrap() {
        let path = file.unwrap().path();
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        let raw = std::fs::read_to_string(&path).unwrap();
        for private in [
            "Do the work.",
            "Read the target.",
            "Round two said fix",
            "Always ask",
            "PRIVATE_SENTINEL",
            "Invalid prompt",
            ".jwt",
        ] {
            assert!(!raw.contains(private), "private content in {path:?}");
        }
        files.insert(path.file_name().unwrap().to_str().unwrap().to_owned());
    }
    for row in &rows {
        let id = row["attempt"].as_str().unwrap();
        assert!(files.remove(&format!("{id}.start")));
        if row["ended_at"].is_u64() {
            assert!(files.remove(&format!("{id}.end")));
        }
    }
    assert!(files.is_empty(), "{files:?}");
    rows
}

pub fn stamp(at: time::OffsetDateTime) -> String {
    format!(
        "{}T{:02}:{:02}:{:02}Z",
        at.date(),
        at.hour(),
        at.minute(),
        at.second()
    )
}

/// A stderr with no room left, its reader, and how many bytes already fill it.
pub fn full_stderr() -> (std::process::Stdio, std::os::unix::net::UnixStream, usize) {
    use std::io::Write;
    use std::os::fd::OwnedFd;

    let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    writer.set_nonblocking(true).unwrap();
    let padding = [b'x'; 4096];
    let mut written = 0;
    loop {
        match writer.write(&padding) {
            Ok(n) => written += n,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("filling test stderr: {error}"),
        }
    }
    writer.set_nonblocking(false).unwrap();
    (OwnedFd::from(writer).into(), reader, written)
}

pub const FULL_FIVE_HOUR: &str =
    r#"echo '[{"usage":{"primary":{"windowMinutes":300,"usedPercent":100}}}]'"#;

/// The ship note read by a takeover, why and the loop.
pub fn machine_request(head: &str, tries: u32, job: u32) -> String {
    format!(
        r#"waiting for a machine: {{"head":"{head}","tries":{tries},"runs":{{"123":{tries}}},"checks":[{{"name":"CI result","run":"123","job":"{job}","behind":["macOS"]}}]}}"#
    )
}

pub fn machine_notes() -> serde_json::Value {
    serde_json::json!([
        {"generation":1, "at":1, "note":machine_request("old", 1, 8)},
        {"generation":1, "at":60, "note":machine_request("head", 1, 9)},
        {"generation":2, "at":960, "note":machine_request("head", 2, 10)}
    ])
}

pub const MACHINE_WAIT: &str =
    "waiting for a machine since 1970-01-01T00:01:00Z: CI result, asked for 2 times";

/// A stand-in command's events for harness scripts that return a verdict.
pub const CODEX_COMMAND: &str = r#"echo '{"type":"item.completed","item":{"id":"one","type":"command_execution","status":"completed","exit_code":0}}'"#;
pub const CLAUDE_COMMAND: &str = r#"echo '{"type":"assistant","message":{"content":[{"type":"tool_use","id":"one","name":"Bash"}]}}'
echo '{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"one","content":"ok","is_error":false}]}}'"#;
