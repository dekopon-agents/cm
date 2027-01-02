//! `cm auth login` against a TLS server standing in for the four vendor hosts, and an `op`
//! that records what it was given. Every value here is made up.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io::{BufReader, Read};
use std::process::{Command as Process, Stdio};
use std::rc::Rc;
use std::time::Instant;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use serde_json::json;
use tokio::net::TcpListener;
use tokio_rustls::rustls;

use super::*;

const ACCESS: &str = "canary-access";
const REFRESH: &str = "canary-refresh";
const CODE: &str = "canary-code";
const ORGANISATION: &str = "canary-organisation";
const CHATGPT: &str = "canary-chatgpt-account";
const SELECTOR: &str = "example.1password.com";

fn chatgpt_access() -> String {
    let claims = json!({"https://api.openai.com/auth": {"chatgpt_account_id": CHATGPT}});
    format!("head.{}.sign", URL_SAFE_NO_PAD.encode(claims.to_string()))
}

/// What the vendor answers. `case` changes one part of a vendor that passes every check.
#[derive(Clone)]
struct Vendor {
    scope: &'static str,
    expires_in: u64,
    profile: (u16, Value),
    /// By the read's number. The last one answers every later read.
    usage: Vec<(u16, Value, Option<&'static str>)>,
    messages: u16,
}

impl Vendor {
    fn claude() -> Self {
        Self {
            scope: "user:profile",
            expires_in: 28_800,
            profile: (200, json!({"organization": {"uuid": ORGANISATION}})),
            usage: vec![(
                200,
                json!({
                    "five_hour": {"utilization": 41.5, "resets_at": "2030-01-01T00:00:00Z"},
                    "seven_day": {"utilization": 73.5, "resets_at": null},
                    "seven_day_opus": null,
                    "extra_usage": {"utilization": 12.5, "is_enabled": true},
                }),
                None,
            )],
            messages: 403,
        }
    }

    fn codex() -> Self {
        let weekly = json!({"used_percent": 73.5, "limit_window_seconds": 604_800});
        Self {
            usage: vec![(
                200,
                json!({"rate_limit": {"primary_window": weekly, "secondary_window": null}}),
                None,
            )],
            ..Self::claude()
        }
    }

    fn answer(&self, seen: &[Seen]) -> (u16, Value, Option<&'static str>) {
        let request = seen.last().unwrap();
        // A vendor can echo what it was sent, so every refusal here does.
        let echo = json!({"error": {"message": request.headers.get("authorization")}});
        let plain = |status, body| (status, body, None);
        match request.target.as_str() {
            "POST platform.claude.com/v1/oauth/token" => plain(
                200,
                json!({"access_token": ACCESS, "refresh_token": REFRESH,
                       "expires_in": self.expires_in, "scope": self.scope}),
            ),
            "GET api.anthropic.com/api/oauth/profile" => {
                plain(self.profile.0, self.profile.1.clone())
            }
            "POST api.anthropic.com/v1/messages" => plain(self.messages, echo),
            "POST auth.openai.com/api/accounts/deviceauth/usercode" => plain(
                200,
                json!({"device_auth_id": "device", "user_code": "ABCD-EFGH", "interval": 0}),
            ),
            "POST auth.openai.com/api/accounts/deviceauth/token" => plain(
                200,
                json!({"authorization_code": CODE, "code_verifier": "verifier"}),
            ),
            "POST auth.openai.com/oauth/token" => plain(
                200,
                json!({"access_token": chatgpt_access(), "refresh_token": REFRESH,
                       "expires_in": self.expires_in}),
            ),
            target if target.ends_with("/usage") => {
                let read = seen.iter().filter(|s| s.target == target).count() - 1;
                let (status, body, retry) = &self.usage[read.min(self.usage.len() - 1)];
                let body = if *status == 200 { body } else { &echo };
                (*status, body.clone(), *retry)
            }
            target => panic!("unexpected request {target}"),
        }
    }
}

#[derive(Clone)]
struct Seen {
    at: Instant,
    target: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

struct Server {
    address: SocketAddr,
    ca: Vec<u8>,
    seen: Rc<RefCell<Vec<Seen>>>,
}

/// Serves on the test's own thread, so run it inside a `LocalSet`.
async fn serve(vendor: Vendor) -> Server {
    let made =
        rcgen::generate_simple_self_signed(VENDOR_HOSTS.map(str::to_owned).to_vec()).unwrap();
    let ca = made.cert.der().to_vec();
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(made.signing_key.serialize_der().into());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![made.cert.der().clone()], key)
        .unwrap();
    let tls = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let kept = Rc::clone(&seen);
    tokio::task::spawn_local(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (tls, vendor, seen) = (tls.clone(), vendor.clone(), Rc::clone(&kept));
            tokio::task::spawn_local(async move {
                let stream = tls.accept(stream).await.unwrap();
                let service = hyper::service::service_fn(|request| {
                    let (vendor, seen) = (vendor.clone(), Rc::clone(&seen));
                    async move { Ok::<_, hyper::Error>(answer(&vendor, &seen, request).await) }
                });
                hyper::server::conn::http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await
                    .ok();
            });
        }
    });
    Server { address, ca, seen }
}

async fn answer(
    vendor: &Vendor,
    seen: &RefCell<Vec<Seen>>,
    request: hyper::Request<Incoming>,
) -> hyper::Response<Full<Bytes>> {
    let (parts, body) = request.into_parts();
    let headers: BTreeMap<String, String> = parts
        .headers
        .iter()
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect();
    let body = body.collect().await.unwrap().to_bytes().to_vec();
    seen.borrow_mut().push(Seen {
        at: Instant::now(),
        target: format!("{} {}{}", parts.method, headers["host"], parts.uri),
        headers,
        body,
    });
    let (status, body, retry) = vendor.answer(&seen.borrow());
    let mut response = hyper::Response::builder().status(status);
    if let Some(retry) = retry {
        response = response.header("retry-after", retry);
    }
    response
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

/// The owner: reads the state out of the address cm printed and pastes the page's code.
struct Owner {
    printed: Rc<RefCell<Vec<u8>>>,
    pasted: bool,
}

impl Read for Owner {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if std::mem::replace(&mut self.pasted, true) {
            return Ok(0);
        }
        let printed = String::from_utf8(self.printed.borrow().clone()).unwrap();
        let state = printed.split("&state=").nth(1).unwrap();
        let line = format!("{CODE}#{}\n", state.lines().next().unwrap());
        buffer[..line.len()].copy_from_slice(line.as_bytes());
        Ok(line.len())
    }
}

struct Screen(Rc<RefCell<Vec<u8>>>);

impl Write for Screen {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
struct Case {
    account: &'static str,
    vendor: Vendor,
    /// The organisation in the CLI's own record. Without one the file is not there.
    record: Option<&'static str>,
    end: End,
    op_exit: u8,
}

impl Case {
    fn claude() -> Self {
        Self {
            account: "claude:example",
            vendor: Vendor::claude(),
            record: Some(ORGANISATION),
            end: End::Store,
            op_exit: 0,
        }
    }

    fn codex() -> Self {
        Self {
            account: "codex",
            vendor: Vendor::codex(),
            record: Some(CHATGPT),
            ..Self::claude()
        }
    }

    fn with(mut self, change: impl FnOnce(&mut Self)) -> Self {
        change(&mut self);
        self
    }
}

/// One `op` process, as it saw itself.
struct Call {
    argv: String,
    selected: bool,
    /// `clean`, or `secret` if a variable held one. The environment itself is the caller's,
    /// with whatever credentials their shell exports, so it is never kept.
    env: String,
    stdin: Vec<u8>,
}

struct Ran {
    result: Result<Outcome, Error>,
    /// Everything cm printed, the outcome or the error included.
    printed: String,
    seen: Vec<Seen>,
    op: Vec<Call>,
}

impl Ran {
    fn count(&self, target: &str) -> usize {
        self.seen.iter().filter(|s| s.target == target).count()
    }

    #[track_caller]
    fn failed(&self, check: &str) {
        let Err(error) = &self.result else {
            panic!("passed: {}", self.printed);
        };
        assert!(error.to_string().starts_with(check), "{error}");
        assert!(self.op.is_empty());
    }
}

const PROFILE: &str = "GET api.anthropic.com/api/oauth/profile";
const USAGE: &str = "GET api.anthropic.com/api/oauth/usage";
const MESSAGES: &str = "POST api.anthropic.com/v1/messages";

/// What the account's own CLIs left in `home`.
fn records(case: &Case, home: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let Some(id) = case.record else {
        return BTreeMap::new();
    };
    [
        (
            ".claude-example/.claude.json",
            json!({"oauthAccount": {"organizationUuid": id}}),
        ),
        (".codex/auth.json", json!({"tokens": {"account_id": id}})),
    ]
    .map(|(path, record)| (home.join(path), record.to_string().into_bytes()))
    .into()
}

/// Writes the stand-in `op`, which keeps a record of each call in a folder under `calls`.
fn stand_in(scratch: &Path, exit: u8) -> (PathBuf, PathBuf) {
    let (op, calls) = (scratch.join("op"), scratch.join("calls"));
    std::fs::create_dir_all(&calls).unwrap();
    let secrets = secrets().map(|secret| format!("*'{secret}'*")).join("|");
    let script = format!(
        r#"#!/bin/sh
d=$(mktemp -d '{}/XXXXXX')
printf '%s\n' "$@" > "$d/argv"
if [ "$OP_ACCOUNT" = '{SELECTOR}' ]; then
    touch "$d/selected"
    echo "$OP_ACCOUNT"
    echo "$OP_ACCOUNT" >&2
fi
case $(env) in
    {secrets}) echo secret > "$d/env" ;;
    *) echo clean > "$d/env" ;;
esac
cat > "$d/stdin"
cat "$d/stdin"
cat "$d/stdin" >&2
exit {exit}
"#,
        calls.display(),
    );
    // Written by a child, so that no other test's fork holds it open for writing.
    let mut child = Process::new("sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(&op)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    (op, calls)
}

fn calls_in(calls: &Path) -> Vec<Call> {
    std::fs::read_dir(calls)
        .unwrap()
        .map(|entry| {
            let call = entry.unwrap().path();
            let text = |name| std::fs::read_to_string(call.join(name)).unwrap();
            Call {
                argv: text("argv"),
                selected: call.join("selected").exists(),
                env: text("env"),
                stdin: text("stdin").into_bytes(),
            }
        })
        .collect()
}

/// Runs `case` with its home at `home`, keeping the stand-in's records in `scratch`.
async fn play(case: Case, home: &Path, scratch: &Path) -> Ran {
    for (path, record) in records(&case, home) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, record).unwrap();
    }
    let (op, calls) = stand_in(scratch, case.op_exit);
    let (result, printed, seen) = tokio::task::LocalSet::new()
        .run_until(async {
            let server = serve(case.vendor).await;
            let ca = reqwest::Certificate::from_der(&server.ca).unwrap();
            let printed = Rc::new(RefCell::new(Vec::new()));
            let login = Login {
                account: Account::parse(case.account).ok().unwrap(),
                vendor: vendor_client(Some([server.address; 4]), Some(ca)).unwrap(),
                home,
                op: op.into(),
                pause: Duration::from_millis(40),
                input: BufReader::new(Owner {
                    printed: Rc::clone(&printed),
                    pasted: false,
                }),
                out: Screen(Rc::clone(&printed)),
            };
            let result = login.run(case.end).await.map_err(Error::from);
            let last = match &result {
                Ok(outcome) => format!("{outcome}\n{}", serde_json::to_string(outcome).unwrap()),
                Err(error) => error.to_string(),
            };
            let printed = String::from_utf8(printed.borrow().clone()).unwrap() + &last;
            let seen = server.seen.borrow().clone();
            (result, printed, seen)
        })
        .await;
    Ran {
        result,
        printed,
        seen,
        op: calls_in(&calls),
    }
}

async fn ran(case: Case) -> Ran {
    let (home, scratch) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    play(case, home.path(), scratch.path()).await
}

#[track_caller]
fn stored(ran: &Ran, item: &str, account: &str) -> Value {
    let [call] = &ran.op[..] else {
        panic!("{} op processes: {}", ran.op.len(), ran.printed);
    };
    assert_eq!(call.argv, format!("item\nedit\n{item}\n--vault\ncm-api\n"));
    let whole: Value = serde_json::from_slice(&call.stdin).unwrap();
    let document = whole["fields"][0]["value"].as_str().unwrap();
    assert_eq!(
        whole,
        json!({"title": item, "category": "SECURE_NOTE", "fields": [
            {"id": "credential", "type": "CONCEALED", "label": "credential", "value": document}
        ]})
    );
    assert!(document.ends_with("}\n"), "the document's own newline");
    let prefix = &crate::hex(&Sha256::digest(document))[..8];
    for shown in [
        format!("stored {item} (sha256 {prefix})"),
        format!("cm quota credential reload {account} --reason \"<why>\""),
        "the access token lives 480 minutes".to_owned(),
    ] {
        assert!(ran.printed.contains(&shown), "{shown}: {}", ran.printed);
    }
    serde_json::from_str(document).unwrap()
}

#[tokio::test]
async fn a_claude_login_that_passes_is_stored_by_one_op() {
    let ran = ran(Case::claude()).await;
    let document = stored(&ran, "cm-api-login-claude-example", "claude:example");
    assert_eq!(document["access"], ACCESS);
    assert_eq!(document["refresh"], REFRESH);
    assert_eq!(document["scopes"], json!(["user:profile"]));

    let targets: Vec<&str> = ran.seen.iter().map(|s| s.target.as_str()).collect();
    let token = "POST platform.claude.com/v1/oauth/token";
    assert_eq!(targets, [token, PROFILE, USAGE, MESSAGES]);
    let exchange: Value = serde_json::from_slice(&ran.seen[0].body).unwrap();
    assert_eq!(exchange["code"], CODE);
    for request in &ran.seen[1..] {
        assert_eq!(request.headers["authorization"], format!("Bearer {ACCESS}"));
        assert_eq!(request.headers["anthropic-beta"], "oauth-2025-04-20");
    }
    assert_eq!(ran.seen[2].headers["user-agent"], "cm-quota/1");
    let model: Value = serde_json::from_slice(&ran.seen[3].body).unwrap();
    assert_eq!(model["max_tokens"], 1);
    for shown in [
        "https://claude.com/cai/oauth/authorize?",
        "&scope=user%3Aprofile&",
        "scopes: user:profile\n",
        "usage: HTTP 200, windows: five_hour, seven_day\n",
        "refused with HTTP 403",
    ] {
        assert!(ran.printed.contains(shown), "{shown}: {}", ran.printed);
    }
    for number in ["41.5", "73.5", "12.5"] {
        assert!(!ran.printed.contains(number), "{}", ran.printed);
    }
}

#[tokio::test]
async fn a_codex_login_that_passes_is_stored_by_one_op() {
    let ran = ran(Case::codex()).await;
    let document = stored(&ran, "cm-api-login-codex", "codex");
    assert_eq!(document["access"], chatgpt_access());
    assert_eq!(document["accountId"], CHATGPT);
    let usage = ran.seen.last().unwrap();
    assert_eq!(usage.target, "GET chatgpt.com/backend-api/wham/usage");
    assert_eq!(usage.headers["chatgpt-account-id"], CHATGPT);
    assert_eq!(usage.headers["user-agent"], "cm-quota/1");
    let shown = "usage: HTTP 200, windows: primary_window (weekly)\n";
    assert!(ran.printed.contains(shown), "{}", ran.printed);
    assert_eq!(ran.count(MESSAGES), 0);
}

/// Each case fails one check alone, with the words its error starts with.
fn failures() -> Vec<(&'static str, Case)> {
    let claude = |change: fn(&mut Case)| Case::claude().with(change);
    let codex = |change: fn(&mut Case)| Case::codex().with(change);
    vec![
        (
            "scopes check failed: asked for user:profile, granted user:profile user:inference.",
            claude(|c| c.vendor.scope = "user:profile user:inference"),
        ),
        (
            "scopes check failed: asked for user:profile, granted user:other.",
            claude(|c| c.vendor.scope = "user:other"),
        ),
        (
            "scopes check failed: asked for user:profile, granted none.",
            claude(|c| c.vendor.scope = ""),
        ),
        (
            "login failed: the access token was already due a refresh",
            claude(|c| c.vendor.expires_in = 60),
        ),
        (
            "identity check failed: this login is not the claude:example profile's organisation.",
            claude(|c| c.record = Some("canary-organisation-2")),
        ),
        (
            "identity check failed: this login is not the claude:example profile's organisation, \
             as cm has no record of one",
            claude(|c| c.record = None),
        ),
        (
            "identity check failed: the profile answer names no organisation id",
            claude(|c| c.vendor.profile.1 = json!({"account": {"uuid": "canary-person"}})),
        ),
        (
            "identity check failed: the profile read: HTTP 500",
            claude(|c| c.vendor.profile.0 = 500),
        ),
        (
            "identity check failed: this login is not the codex profile's organisation.",
            codex(|c| c.record = Some("canary-chatgpt-account-2")),
        ),
        (
            "identity check failed: this login is not the codex profile's organisation, as cm",
            codex(|c| c.record = None),
        ),
        (
            "usage check failed: HTTP 403",
            claude(|c| c.vendor.usage[0].0 = 403),
        ),
        (
            "usage check failed: the answer has neither a five-hour nor a weekly window",
            claude(|c| {
                c.vendor.usage[0].1 = json!({"five_hour": null, "seven_day_opus":
                    {"utilization": 1, "resets_at": null}});
            }),
        ),
        (
            "usage check failed: the answer has neither a five-hour nor a weekly window",
            codex(|c| {
                c.vendor.usage[0].1 =
                    json!({"rate_limit": {"primary_window": {"limit_window_seconds": 60}}});
            }),
        ),
        (
            "denial check failed: HTTP 200: this login can run models",
            claude(|c| c.vendor.messages = 200),
        ),
        (
            "denial check failed: not shown: a model request got HTTP 404",
            claude(|c| c.vendor.messages = 404),
        ),
    ]
}

#[tokio::test]
async fn each_failing_check_is_named_and_spawns_no_op() {
    for (words, case) in failures() {
        ran(case).await.failed(words);
    }
}

#[tokio::test]
async fn an_older_profile_answer_names_the_organisation_at_the_top() {
    let older = json!({"organizationUuid": ORGANISATION});
    let ran = ran(Case::claude().with(|c| c.vendor.profile.1 = older)).await;
    assert!(ran.result.is_ok(), "{}", ran.printed);
}

#[tokio::test]
async fn a_failed_check_ends_the_run() {
    let ran = ran(Case::claude().with(|c| c.vendor.usage[0].0 = 401)).await;
    ran.failed("usage check failed: HTTP 401");
    assert_eq!(ran.count(MESSAGES), 0);
}

#[tokio::test]
async fn no_store_reads_usage_six_times_apart_and_spawns_no_op() {
    let ran = ran(Case::claude().with(|c| c.end = End::Drop)).await;
    assert!(ran.result.is_ok(), "{}", ran.printed);
    assert!(ran.op.is_empty());
    let reads: Vec<Instant> = ran
        .seen
        .iter()
        .filter(|s| s.target == USAGE)
        .map(|s| s.at)
        .collect();
    assert_eq!(reads.len(), 6);
    for pair in reads.windows(2) {
        assert!(pair[1] - pair[0] >= Duration::from_millis(40));
    }
    assert_eq!(ran.printed.matches("usage: HTTP 200").count(), 6);
    assert!(ran.printed.contains("The login was not stored."));
    // One token exchange, so all six reads are on one access token.
    assert_eq!(ran.count("POST platform.claude.com/v1/oauth/token"), 1);
}

fn limited_on_the_fifth() -> Case {
    Case::claude().with(|c| {
        c.end = End::Drop;
        let passes = c.vendor.usage[0].clone();
        c.vendor.usage = vec![passes; 6];
        c.vendor.usage[4] = (429, Value::Null, Some("300"));
    })
}

#[tokio::test]
async fn a_rate_limit_among_the_six_reads_fails_with_its_retry_after() {
    let ran = ran(limited_on_the_fifth()).await;
    ran.failed("usage check failed: HTTP 429, Retry-After: 300");
    assert_eq!(ran.count(USAGE), 6);
    assert!(ran.printed.contains("usage: HTTP 429, Retry-After: 300\n"));
    assert_eq!(ran.count(MESSAGES), 0);
}

#[tokio::test]
async fn a_read_that_passes_shows_its_retry_after() {
    let ran = ran(Case::claude().with(|c| c.vendor.usage[0].2 = Some("300"))).await;
    assert!(ran.result.is_ok(), "{}", ran.printed);
    let shown = "usage: HTTP 200, Retry-After: 300, windows: five_hour, seven_day\n";
    assert!(ran.printed.contains(shown), "{}", ran.printed);
}

#[test]
fn an_answer_that_is_not_json_shows_its_status() {
    let answer = Answer {
        head: Head {
            status: reqwest::StatusCode::OK,
            retry_after: Some("300".to_owned()),
        },
        body: b"<html>".to_vec(),
    };
    let error = answer.json().unwrap_err().to_string();
    assert!(
        error.starts_with("HTTP 200, Retry-After: 300: the answer is not JSON"),
        "{error}"
    );
}

#[track_caller]
fn check_recovery(error: &str, item: &str) {
    assert!(
        error.ends_with(&format!(
            "The login was dropped. Check that the item {item} exists in the vault cm-api. \
             If you have multiple 1Password accounts, export OP_ACCOUNT before starting cm. \
             Choose the account that holds the cm-api vault. Then run the command again"
        )),
        "{error}"
    );
}

#[tokio::test]
async fn an_op_that_fails_fails_the_command() {
    let ran = ran(Case::claude().with(|c| c.op_exit = 3)).await;
    assert_eq!(ran.op.len(), 1, "op is not tried again");
    let error = ran.result.err().unwrap().to_string();
    assert!(
        error.starts_with("op item edit ended with exit status: 3. "),
        "{error}"
    );
    check_recovery(&error, "cm-api-login-claude-example");
}

#[tokio::test]
async fn an_op_that_cannot_start_fails_the_command() {
    let mut login = Login {
        account: Account::Codex,
        vendor: vendor_client(None, None).unwrap(),
        home: Path::new("/"),
        op: "/no/such/op".into(),
        pause: Duration::ZERO,
        input: io::empty(),
        out: io::sink(),
    };
    let error = login.store(b"{}\n").err().unwrap().to_string();
    assert!(
        error.starts_with("op item edit: could not start"),
        "{error}"
    );
    check_recovery(&error, "cm-api-login-codex");
}

fn files(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    found
}

fn secrets() -> [String; 6] {
    let [access, refresh, code, organisation, chatgpt] =
        [ACCESS, REFRESH, CODE, ORGANISATION, CHATGPT].map(str::to_owned);
    [
        access,
        refresh,
        code,
        organisation,
        chatgpt,
        chatgpt_access(),
    ]
}

#[track_caller]
fn no_secret(text: &str, place: &str) {
    for secret in secrets() {
        assert!(!text.contains(&secret), "{secret} in {place}: {text}");
    }
}

/// Stands for a credential the shell that runs the tests exports.
const EXPORTED: (&str, &str) = ("CM_TEST_EXPORTED", "exported-credential");

#[track_caller]
fn no_exported_value(root: &Path) {
    for (path, bytes) in files(root) {
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(EXPORTED.1), "in {}", path.display());
    }
}

#[test]
fn the_stand_in_op_tells_a_secret_in_its_environment_and_keeps_none_of_it() {
    for (held, seen) in secrets()
        .into_iter()
        .map(|secret| (secret, "secret\n"))
        .chain([("nothing of the login's".to_owned(), "clean\n")])
    {
        let scratch = tempfile::tempdir().unwrap();
        let (op, calls) = stand_in(scratch.path(), 0);
        let out = Process::new(op)
            .env("HELD", format!("a {held} b"))
            .env(EXPORTED.0, EXPORTED.1)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success());
        let [call] = &calls_in(&calls)[..] else {
            panic!("one call");
        };
        assert_eq!(call.env, seen, "{held}");
        no_exported_value(scratch.path());
    }
}

const AUDIT: &str = "CM_TEST_AUTH_AUDIT";

/// Runs every case in a process of its own, whose home and temporary folder are watched and
/// whose output is read whole, so what the login library prints is read too.
#[test]
fn a_login_goes_nowhere_but_ops_stdin() {
    let watched = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let (home, tmp) = (watched.path().join("home"), watched.path().join("tmp"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&tmp).unwrap();
    let out = Process::new(std::env::current_exe().unwrap())
        .args(["--exact", "auth::tests::audited", "--ignored"])
        .arg("--nocapture")
        .current_dir(&home)
        .env("HOME", &home)
        .env("TMPDIR", &tmp)
        .env(AUDIT, scratch.path())
        .env("OP_ACCOUNT", SELECTOR)
        // No setting of the owner's can send a login elsewhere.
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .env(EXPORTED.0, EXPORTED.1)
        .output()
        .unwrap();
    let printed = [out.stdout, out.stderr].concat();
    let printed = String::from_utf8(printed).unwrap();
    assert!(out.status.success(), "{printed}");
    assert!(printed.contains("1 passed"), "{printed}");
    // The library's own prompt, on the real stderr.
    assert!(printed.contains("Enter code: ABCD-EFGH"), "{printed}");
    no_secret(&printed, "the process's output");
    assert!(!printed.contains(SELECTOR));
    no_exported_value(scratch.path());
    assert_eq!(files(&tmp), BTreeMap::new());
}

#[tokio::test]
#[ignore = "a_login_goes_nowhere_but_ops_stdin runs it"]
async fn audited() {
    let scratch = PathBuf::from(std::env::var_os(AUDIT).unwrap());
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let passes = [Case::claude(), Case::codex()];
    let stores = passes
        .iter()
        .cloned()
        .chain(passes.iter().cloned().map(|c| c.with(|c| c.op_exit = 1)));
    let drops = passes
        .iter()
        .cloned()
        .map(|c| c.with(|c| c.end = End::Drop))
        .chain([limited_on_the_fifth()])
        .chain(failures().into_iter().map(|(_, case)| case));
    let cases = stores.map(|c| (c, 1)).chain(drops.map(|c| (c, 0)));
    let mut expected = BTreeMap::new();
    for (number, (case, edits)) in cases.enumerate() {
        let home = home.join(number.to_string());
        expected.extend(records(&case, &home));
        let exit = case.op_exit;
        let ran = play(case, &home, &scratch.join(number.to_string())).await;
        no_secret(&ran.printed, "what cm printed");
        assert!(!ran.printed.contains(SELECTOR));
        assert_eq!(ran.op.len(), edits, "case {number}");
        for call in &ran.op {
            assert!(call.selected);
            assert!(call.argv.starts_with("item\nedit\n"));
            if exit == 0 {
                assert!(ran.result.is_ok(), "{}", ran.printed);
            } else {
                let error = ran.result.as_ref().err().unwrap().to_string();
                assert!(error.contains(&format!("exit status: {exit}.")), "{error}");
                assert!(error.contains("OP_ACCOUNT"), "{error}");
            }
            no_secret(&call.argv, "op's argv");
            assert_eq!(call.env, "clean\n", "op's environment");
        }
    }
    // The home is the working directory too. It holds the CLIs' records, unchanged, alone.
    assert_eq!(files(&home), expected);
}

/// The library's reqwest brings ring and cm's brings aws-lc-rs. rustls panics when it must
/// pick between two by itself, so both clients are used here, each way round.
#[tokio::test]
async fn both_tls_providers_work_in_one_process() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let server = serve(Vendor::claude()).await;
            let ca = reqwest::Certificate::from_der(&server.ca).unwrap();
            let library = vendor_client(Some([server.address; 4]), Some(ca)).unwrap();
            let ca = ::reqwest::Certificate::from_der(&server.ca).unwrap();
            let own = ::reqwest::Client::builder()
                .no_proxy()
                .tls_certs_only([ca])
                .resolve("api.anthropic.com", server.address)
                .build()
                .unwrap();
            for _ in 0..2 {
                let answer = library.get(PROFILE_URL).send().await.unwrap();
                assert_eq!(answer.status().as_u16(), 200);
                let answer = own.get(PROFILE_URL).send().await.unwrap();
                assert_eq!(answer.status().as_u16(), 200);
            }
            // cm's API client, with no test options.
            assert!(::reqwest::Client::builder().build().is_ok());
        })
        .await;
}

/// The login library was split out so that its users carry none of these.
#[test]
fn the_login_library_brings_no_other_dekopon_crate_and_no_aws_sdk() {
    let names: Vec<&str> = include_str!("../../Cargo.lock")
        .lines()
        .filter_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
        .filter(|name| name.starts_with("dekopon-") || name.starts_with("aws-"))
        .collect();
    let expected = [
        "aws-lc-rs",
        "aws-lc-sys",
        "dekopon-core",
        "dekopon-model-auth",
    ];
    assert_eq!(names, expected);
}
