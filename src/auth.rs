//! `cm auth login`: makes a subscription login of the API's own, checks it against the vendor
//! and hands it to one `op` process on stdin. The login lives in this process's memory only.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;
use std::time::Duration;

use dekopon_model_auth::{chatgpt, claude};
use reqwest_012 as reqwest;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::Ctx;
use crate::error::Error;
use crate::run::Account;
use crate::spawn::{Class, Mode, Spec};
use crate::tokens::now;

/// The vault that holds one item for each account.
const VAULT: &str = "cm-api";
const ACCOUNT_HELP: &str = "If you have multiple 1Password accounts, export OP_ACCOUNT before \
                            starting cm. Choose the account that holds the cm-api vault.";
/// The one scope a Claude login asks for: it reads the profile and usage, and runs no model.
const SCOPES: [&str; 1] = ["user:profile"];
/// The API reads usage with this User-Agent, so the login is checked with it.
const USER_AGENT: &str = "cm-quota/1";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const PROFILE_URL: &str = "https://api.anthropic.com/api/oauth/profile";
const CLAUDE_USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";
const MESSAGES_URL: &str = "https://api.anthropic.com/v1/messages";
const CHATGPT_USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const OAUTH_BETA: (&str, &str) = ("anthropic-beta", "oauth-2025-04-20");

/// Every host a login, its checks or a refresh reaches.
const VENDOR_HOSTS: [&str; 4] = [
    "platform.claude.com",
    "api.anthropic.com",
    "auth.openai.com",
    "chatgpt.com",
];

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Log in to an account for the API, check the login and store it in 1Password.
    ///
    /// Run it yourself, in a terminal. For claude:<profile>, open the address it prints, signed
    /// in to that profile's organisation, and paste back the code. For codex, enter the code it
    /// prints on the page it names. cm then checks the scopes granted, that the organisation is
    /// the one the account's own CLI is logged in to, one usage read and, for Claude, that a
    /// model request is refused. If a check fails, the login is dropped.
    ///
    /// To store the login, cm sends the whole item to `op item edit` on stdin, once, for one
    /// Touch ID. That leaves no way for `op` to read an account choice on stdin.
    /// The item cm-api-login-<name> must already exist in the vault cm-api. cm keeps no copy.
    #[command(after_help = format!("{ACCOUNT_HELP} \
The <ACCOUNT> argument selects the subscription.\n\nExamples:\n  \
cm auth login claude:example --no-store   check a login and drop it (takes a minute)\n  \
cm auth login claude:example              check a login and store it"))]
    Login {
        /// codex or claude:<profile>.
        account: String,
        /// Read usage six times, ten seconds apart, then drop the login. Does not start op.
        #[arg(long)]
        no_store: bool,
    },
}

pub(crate) async fn run(ctx: &Ctx, command: Command) -> Result<(), Error> {
    let Command::Login { account, no_store } = command;
    let account = Account::parse(&account).map_err(|error| Error::Input(error.to_string()))?;
    if !io::stdin().is_terminal() || !io::stderr().is_terminal() {
        return Err(Failure::NeedsTerminal.into());
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).ok_or_else(|| {
        Error::Input("HOME is needed to find the account's own CLI login".to_owned())
    })?;
    let login = Login {
        account,
        vendor: vendor_client(None, None).map_err(Failure::Client)?,
        home: &home,
        op: "op".into(),
        pause: Duration::from_secs(10),
        input: io::stdin().lock(),
        out: io::stderr(),
    };
    let end = if no_store { End::Drop } else { End::Store };
    let outcome = login.run(end).await?;
    ctx.show(&outcome, || outcome.to_string())
}

/// The one client that carries a login. Only tests give the vendor hosts an address, in the
/// order of `VENDOR_HOSTS`, and a CA of their own. It ignores proxy settings and follows no
/// redirect, so the environment cannot send a login elsewhere.
fn vendor_client(
    addresses: Option<[SocketAddr; VENDOR_HOSTS.len()]>,
    extra_ca: Option<reqwest::Certificate>,
) -> reqwest::Result<reqwest::Client> {
    let mut client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT);
    for (host, address) in VENDOR_HOSTS
        .into_iter()
        .zip(addresses.into_iter().flatten())
    {
        client = client.resolve(host, address);
    }
    if let Some(ca) = extra_ca {
        client = client.add_root_certificate(ca);
    }
    client.build()
}

#[derive(Clone, Copy)]
enum End {
    Store,
    Drop,
}

impl End {
    /// The API reads usage again and again on one access token. One read would not show a
    /// limit on that, so the run that stores nothing takes the time to look for one.
    fn usage_reads(self) -> u32 {
        match self {
            Self::Store => 1,
            Self::Drop => 6,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Outcome {
    Stored {
        account: String,
        item: String,
        sha256_prefix: String,
        next: String,
    },
    Dropped {
        account: String,
    },
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stored {
                item,
                sha256_prefix,
                next,
                ..
            } => write!(
                f,
                "stored {item} (sha256 {sha256_prefix})\nnext: {next}\nIts answer shows the same \
                 prefix once the API holds this login."
            ),
            Self::Dropped { account } => {
                write!(f, "{account} passed every check. The login was not stored.")
            }
        }
    }
}

/// A new login in the library's own types, which print no secret.
enum Fresh<'a> {
    Claude {
        profile: &'a str,
        login: claude::LoginDocument,
        held: claude::ResolvedCredential,
    },
    Codex {
        login: chatgpt::LoginDocument,
        held: chatgpt::ResolvedCredential,
    },
}

impl Fresh<'_> {
    fn document(&self) -> &[u8] {
        match self {
            Self::Claude { login, .. } => login.document.expose(),
            Self::Codex { login, .. } => login.document.expose(),
        }
    }
}

struct Login<'a, R, W> {
    account: Account<'a>,
    vendor: reqwest::Client,
    home: &'a Path,
    op: OsString,
    /// Between two usage reads.
    pause: Duration,
    input: R,
    out: W,
}

impl<'a, R: BufRead, W: Write> Login<'a, R, W> {
    async fn run(mut self, end: End) -> Result<Outcome, Failure> {
        let account = self.account;
        let (fresh, minutes) = match account {
            Account::Claude(profile) => self.claude(profile).await?,
            Account::Codex => self.codex().await?,
        };
        self.identity(&fresh).await?;
        self.say(format_args!(
            "identity: the organisation {account} is logged in to"
        ))?;
        self.usage(&fresh, end.usage_reads()).await?;
        if let Fresh::Claude { held, .. } = &fresh {
            let status = self.denial(held).await.map_err(Failure::Denial)?;
            self.say(format_args!(
                "denial: a model request was refused with HTTP {}",
                status.as_u16()
            ))?;
        }
        self.say(format_args!("the access token lives {minutes} minutes"))?;
        match end {
            End::Drop => Ok(Outcome::Dropped {
                account: self.account.to_string(),
            }),
            End::Store => self.store(fresh.document()),
        }
    }

    fn say(&mut self, line: fmt::Arguments<'_>) -> Result<(), Failure> {
        writeln!(self.out, "{line}").map_err(Failure::Terminal)
    }

    async fn claude(&mut self, profile: &'a str) -> Result<(Fresh<'a>, u64), Failure> {
        let account = self.account;
        let started = claude::login(&SCOPES).map_err(LoginError::from)?;
        self.say(format_args!(
            "Open this address, signed in to the organisation of {account}:\n\n{}\n\nPaste the code \
             the page shows and press Enter:",
            started.authorize_url()
        ))?;
        let mut pasted = String::new();
        self.input
            .read_line(&mut pasted)
            .map_err(Failure::Terminal)?;
        let login = started
            .finish_document(&self.vendor, &pasted.into())
            .await
            .map_err(|error| match error {
                claude::ClaudeError::NoGrantedScopes => Failure::Scopes(Vec::new()),
                error => LoginError::from(error).into(),
            })?;
        let granted: BTreeSet<&str> = login.scopes.iter().map(String::as_str).collect();
        if granted != BTreeSet::from(SCOPES) {
            return Err(Failure::Scopes(login.scopes));
        }
        self.say(format_args!("scopes: {}", SCOPES.join(" ")))?;

        let holder = claude::CredentialMemory::from_document(login.document.expose(), unsaved)
            .map(Arc::new)
            .map_err(LoginError::from)?;
        let minutes = minutes_left(holder.status().map_err(LoginError::from)?.expires_at);
        let client = claude::RefreshClient::new(self.vendor.clone(), REQUEST_TIMEOUT);
        let held = holder.current(&client).await.map_err(LoginError::from)?;
        if held.refresh.is_some() {
            return Err(LoginError::Refreshed.into());
        }
        Ok((
            Fresh::Claude {
                profile,
                login,
                held,
            },
            minutes,
        ))
    }

    /// The library prints the page's address and the code to enter on stderr.
    async fn codex(&self) -> Result<(Fresh<'a>, u64), Failure> {
        let login = chatgpt::login_document(&self.vendor)
            .await
            .map_err(LoginError::from)?;
        let holder = chatgpt::CredentialMemory::from_document(login.document.expose(), unsaved)
            .map(Arc::new)
            .map_err(LoginError::from)?;
        let minutes = minutes_left(holder.status().map_err(LoginError::from)?.expires_at);
        let client = chatgpt::RefreshClient::new(self.vendor.clone(), REQUEST_TIMEOUT);
        let held = holder.current(&client).await.map_err(LoginError::from)?;
        if held.refresh.is_some() {
            return Err(LoginError::Refreshed.into());
        }
        Ok((Fresh::Codex { login, held }, minutes))
    }

    /// Whether the login is in the organisation the account's own CLI is logged in to.
    async fn identity(&self, fresh: &Fresh<'_>) -> Result<(), Failure> {
        let checked = match fresh {
            Fresh::Claude { profile, held, .. } => self.claude_identity(profile, held).await,
            Fresh::Codex { login, .. } => {
                recorded::<CodexRecord>(&self.home.join(".codex/auth.json"))
                    .and_then(|record| record.same(&login.account_id))
            }
        };
        checked.map_err(|why| Failure::Identity {
            account: self.account.to_string(),
            why,
        })
    }

    async fn claude_identity(
        &self,
        profile: &str,
        held: &claude::ResolvedCredential,
    ) -> Result<(), IdentityError> {
        let path = self.home.join(format!(".claude-{profile}/.claude.json"));
        let record = recorded::<ClaudeRecord>(&path)?;
        let answer = send(self.anthropic(reqwest::Method::GET, PROFILE_URL, held))
            .await
            .and_then(Answer::json)
            .map_err(IdentityError::Profile)?;
        let organisation = answer
            .pointer("/organization/uuid")
            .or_else(|| answer.get("organizationUuid"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or(IdentityError::Unnamed)?;
        record.same(organisation)
    }

    fn anthropic(
        &self,
        method: reqwest::Method,
        url: &str,
        held: &claude::ResolvedCredential,
    ) -> reqwest::RequestBuilder {
        self.vendor
            .request(method, url)
            .bearer_auth(held.access.expose())
            .header(OAUTH_BETA.0, OAUTH_BETA.1)
    }

    /// Prints every read. A 429 does not end the reads: the ones after it show whether the
    /// vendor lets up.
    async fn usage(&mut self, fresh: &Fresh<'_>, reads: u32) -> Result<(), Failure> {
        let mut limited = None;
        for read in 0..reads {
            if read > 0 {
                tokio::time::sleep(self.pause).await;
            }
            let (request, windows): (_, fn(&Value) -> Vec<Window>) = match fresh {
                Fresh::Claude { held, .. } => (
                    self.anthropic(reqwest::Method::GET, CLAUDE_USAGE_URL, held),
                    claude_windows,
                ),
                Fresh::Codex { held, .. } => (
                    self.vendor
                        .get(CHATGPT_USAGE_URL)
                        .bearer_auth(held.access.expose())
                        .header("ChatGPT-Account-Id", &held.account_id),
                    codex_windows,
                ),
            };
            let answer = send(request).await.map_err(UsageError::Read)?;
            let head = answer.head.clone();
            if !head.status.is_success() {
                self.say(format_args!("usage: {head}"))?;
                if head.status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    limited.get_or_insert(head);
                    continue;
                }
                return Err(UsageError::Read(AnswerError::Refused(head)).into());
            }
            let windows = windows(&answer.json().map_err(UsageError::Read)?);
            let names: Vec<&str> = windows.iter().map(|w| w.name.as_str()).collect();
            self.say(format_args!(
                "usage: {head}, windows: {}",
                if names.is_empty() {
                    "none".to_owned()
                } else {
                    names.join(", ")
                }
            ))?;
            if windows.iter().all(|w| matches!(w.span, Span::Other)) {
                return Err(UsageError::NoWindow.into());
            }
        }
        match limited {
            Some(head) => Err(UsageError::Read(AnswerError::Refused(head)).into()),
            None => Ok(()),
        }
    }

    /// The smallest model request there is. A login with `user:profile` alone is refused it.
    async fn denial(
        &self,
        held: &claude::ResolvedCredential,
    ) -> Result<reqwest::StatusCode, DenialError> {
        let body = serde_json::json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 1,
            "messages": [{"role": "user", "content": "."}],
        });
        let answer = send(
            self.anthropic(reqwest::Method::POST, MESSAGES_URL, held)
                .header("anthropic-version", "2023-06-01")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_string()),
        )
        .await
        .map_err(DenialError::Unanswered)?;
        let status = answer.head.status;
        match status.as_u16() {
            401 | 403 => Ok(status),
            _ if status.is_success() => Err(DenialError::Allowed(status)),
            _ => Err(DenialError::NotShown(status)),
        }
    }

    /// Writes the whole item with one `op`. Its output can show the item, so only its exit
    /// status is used.
    fn store(&mut self, document: &[u8]) -> Result<Outcome, Failure> {
        let account = self.account.to_string();
        let item = format!("cm-api-login-{}", account.replace(':', "-"));
        let failed = |why| Failure::Store {
            item: item.clone(),
            why,
        };
        let credential =
            std::str::from_utf8(document).map_err(|cause| failed(StoreError::NotText(cause)))?;
        let whole = serde_json::json!({
            "title": item,
            "category": "SECURE_NOTE",
            "fields": [{
                "id": "credential",
                "type": "CONCEALED",
                "label": "credential",
                "value": credential,
            }],
        })
        .to_string();
        self.say(format_args!("storing the login with op, for one Touch ID"))?;
        let mut op = Spec::new(&self.op);
        op.args(["item", "edit", &item, "--vault", VAULT]);
        let ended = op
            .start(
                "op item edit",
                Mode::Run {
                    class: Class::Network,
                    shorter: None,
                    stdin: Some(whole.as_bytes()),
                },
            )
            .map_err(|cause| failed(StoreError::Spawn(Box::new(cause.into()))))?;
        if !ended.status.success() {
            return Err(failed(StoreError::Ended(ended.status)));
        }
        Ok(Outcome::Stored {
            sha256_prefix: crate::hex(&Sha256::digest(document)[..4]),
            next: format!("cm quota credential reload {account} --reason \"<why>\""),
            account,
            item,
        })
    }
}

/// The holder is dropped with the login, so a rotation has nowhere to be saved.
async fn unsaved<T>(_rotated: T) -> Result<(), io::ErrorKind> {
    Err(io::ErrorKind::Unsupported)
}

/// To the nearest minute, as the vendor's lifetime has already lost a moment.
fn minutes_left(expires_at: Option<u64>) -> u64 {
    (expires_at.unwrap_or_default().saturating_sub(now()) + 30) / 60
}

#[derive(Clone, Copy)]
enum Span {
    FiveHour,
    Weekly,
    Other,
}

struct Window {
    name: String,
    span: Span,
}

/// `five_hour`, `seven_day` and the windows shaped like them.
fn claude_windows(answer: &Value) -> Vec<Window> {
    answer
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(_, window)| {
            window.get("utilization").is_some() && window.get("resets_at").is_some()
        })
        .map(|(name, _)| Window {
            name: name.escape_debug().to_string(),
            span: match name.as_str() {
                "five_hour" => Span::FiveHour,
                "seven_day" => Span::Weekly,
                _ => Span::Other,
            },
        })
        .collect()
}

/// A plan can have the weekly window as its primary one, so only the length tells them apart.
fn codex_windows(answer: &Value) -> Vec<Window> {
    ["primary_window", "secondary_window"]
        .into_iter()
        .filter_map(|name| {
            let window = answer.get("rate_limit")?.get(name)?.as_object()?;
            let (span, length) = match window.get("limit_window_seconds").and_then(Value::as_u64) {
                Some(18_000) => (Span::FiveHour, "five-hour"),
                Some(604_800) => (Span::Weekly, "weekly"),
                _ => (Span::Other, "another length"),
            };
            Some(Window {
                name: format!("{name} ({length})"),
                span,
            })
        })
        .collect()
}

/// What an account's own CLI recorded about its login. Only the organisation is read.
trait Record: serde::de::DeserializeOwned {
    fn organisation(&self) -> Option<&str>;

    fn same(&self, organisation: &str) -> Result<(), IdentityError> {
        match self.organisation() {
            Some(recorded) if recorded == organisation => Ok(()),
            _ => Err(IdentityError::Another),
        }
    }
}

#[derive(Deserialize)]
struct ClaudeRecord {
    #[serde(rename = "oauthAccount")]
    account: Option<ClaudeAccount>,
}

#[derive(Deserialize)]
struct ClaudeAccount {
    #[serde(rename = "organizationUuid")]
    organisation: Option<String>,
}

impl Record for ClaudeRecord {
    fn organisation(&self) -> Option<&str> {
        self.account.as_ref()?.organisation.as_deref()
    }
}

#[derive(Deserialize)]
struct CodexRecord {
    tokens: Option<CodexTokens>,
}

#[derive(Deserialize)]
struct CodexTokens {
    account_id: Option<String>,
}

impl Record for CodexRecord {
    fn organisation(&self) -> Option<&str> {
        self.tokens.as_ref()?.account_id.as_deref()
    }
}

fn recorded<T: Record>(path: &Path) -> Result<T, IdentityError> {
    let no_record = |why| IdentityError::NoRecord {
        path: path.to_owned(),
        why,
    };
    let bytes = std::fs::read(path).map_err(|cause| no_record(RecordError::Read(cause)))?;
    // The file holds the CLI's own login, and a type error quotes what it found.
    let record: T = serde_json::from_slice(&bytes).map_err(|cause| {
        no_record(RecordError::Shape {
            line: cause.line(),
            column: cause.column(),
        })
    })?;
    if record.organisation().is_none_or(str::is_empty) {
        return Err(no_record(RecordError::Empty));
    }
    Ok(record)
}

/// What is shown of any answer.
#[derive(Clone, Debug)]
pub struct Head {
    status: reqwest::StatusCode,
    retry_after: Option<String>,
}

struct Answer {
    head: Head,
    body: Vec<u8>,
}

impl Answer {
    /// A vendor's error can echo the token it was sent, so the body of one is never shown.
    fn json(self) -> Result<Value, AnswerError> {
        if !self.head.status.is_success() {
            return Err(AnswerError::Refused(self.head));
        }
        serde_json::from_slice(&self.body).map_err(|cause| AnswerError::NotJson {
            head: self.head,
            cause,
        })
    }
}

async fn send(request: reqwest::RequestBuilder) -> Result<Answer, AnswerError> {
    let response = request.send().await.map_err(AnswerError::Unanswered)?;
    Ok(Answer {
        head: Head {
            status: response.status(),
            retry_after: response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .map(|value| value.as_bytes().escape_ascii().to_string()),
        },
        body: response
            .bytes()
            .await
            .map_err(AnswerError::Unanswered)?
            .to_vec(),
    })
}

/// Why `auth login` stopped. No token, organisation or account id appears in one.
#[derive(Debug)]
pub enum Failure {
    NeedsTerminal,
    Terminal(io::Error),
    Client(reqwest::Error),
    Login(LoginError),
    /// The scopes granted, which are not the ones asked for.
    Scopes(Vec<String>),
    Identity {
        account: String,
        why: IdentityError,
    },
    Usage(UsageError),
    Denial(DenialError),
    Store {
        item: String,
        why: StoreError,
    },
}

#[derive(Debug)]
pub enum LoginError {
    Claude(claude::ClaudeError),
    Codex(chatgpt::ChatGptError),
    /// The access token was so short-lived that the library refreshed it, which spent the
    /// refresh token in the document cm would have stored.
    Refreshed,
}

#[derive(Debug)]
pub enum IdentityError {
    NoRecord { path: PathBuf, why: RecordError },
    Profile(AnswerError),
    Unnamed,
    Another,
}

#[derive(Debug)]
pub enum RecordError {
    Read(io::Error),
    Shape { line: usize, column: usize },
    Empty,
}

#[derive(Debug)]
pub enum UsageError {
    Read(AnswerError),
    NoWindow,
}

#[derive(Debug)]
pub enum DenialError {
    Unanswered(AnswerError),
    Allowed(reqwest::StatusCode),
    NotShown(reqwest::StatusCode),
}

#[derive(Debug)]
pub enum StoreError {
    NotText(std::str::Utf8Error),
    /// `op` did not start, take its stdin or end in time.
    Spawn(Box<Error>),
    Ended(ExitStatus),
}

#[derive(Debug)]
pub enum AnswerError {
    Unanswered(reqwest::Error),
    Refused(Head),
    NotJson {
        head: Head,
        cause: serde_json::Error,
    },
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Self {
        Self::Auth(Box::new(failure))
    }
}

impl From<LoginError> for Failure {
    fn from(error: LoginError) -> Self {
        Self::Login(error)
    }
}

impl From<UsageError> for Failure {
    fn from(error: UsageError) -> Self {
        Self::Usage(error)
    }
}

impl From<claude::ClaudeError> for LoginError {
    fn from(error: claude::ClaudeError) -> Self {
        Self::Claude(error)
    }
}

impl From<chatgpt::ChatGptError> for LoginError {
    fn from(error: chatgpt::ChatGptError) -> Self {
        Self::Codex(error)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const DROPPED: &str = "The login was dropped.";
        match self {
            Self::NeedsTerminal => f.write_str(
                "cm auth login needs a terminal on stdin and stderr, as a person finishes the \
                 login in a browser. Run it in one, without a pipe",
            ),
            Self::Terminal(cause) => write!(f, "the terminal: {cause}. {DROPPED}"),
            Self::Client(cause) => write!(f, "the vendor's client: {}", chain(cause)),
            Self::Login(why) => write!(f, "login failed: {why}"),
            Self::Scopes(granted) => {
                write!(
                    f,
                    "scopes check failed: asked for {}, granted ",
                    SCOPES.join(" ")
                )?;
                if granted.is_empty() {
                    f.write_str("none")?;
                } else {
                    write!(f, "{}", granted.join(" ").escape_debug())?;
                }
                write!(f, ". {DROPPED}")
            }
            Self::Identity { account, why } => {
                f.write_str("identity check failed: ")?;
                match why {
                    IdentityError::Another => {
                        write!(f, "this login is not the {account} profile's organisation")?;
                    }
                    IdentityError::NoRecord { path, why } => write!(
                        f,
                        "this login is not the {account} profile's organisation, as cm has no \
                         record of one: {}: {why}",
                        path.display()
                    )?,
                    IdentityError::Unnamed => {
                        f.write_str("the profile answer names no organisation id")?;
                    }
                    IdentityError::Profile(why) => write!(f, "the profile read: {why}")?,
                }
                write!(f, ". {DROPPED}")
            }
            Self::Usage(UsageError::Read(why)) => {
                write!(f, "usage check failed: {why}. {DROPPED}")
            }
            Self::Usage(UsageError::NoWindow) => write!(
                f,
                "usage check failed: the answer has neither a five-hour nor a weekly window. \
                 {DROPPED}"
            ),
            Self::Denial(why) => {
                f.write_str("denial check failed: ")?;
                match why {
                    DenialError::Unanswered(why) => write!(f, "not shown: {why}")?,
                    DenialError::Allowed(status) => {
                        write!(f, "HTTP {}: this login can run models", status.as_u16())?;
                    }
                    DenialError::NotShown(status) => write!(
                        f,
                        "not shown: a model request got HTTP {}, not 401 or 403",
                        status.as_u16()
                    )?,
                }
                write!(f, ". {DROPPED}")
            }
            Self::Store { item, why } => {
                match why {
                    StoreError::NotText(cause) => write!(f, "the login's document: {cause}")?,
                    StoreError::Spawn(cause) => cause.fmt(f)?,
                    StoreError::Ended(status) => write!(f, "op item edit ended with {status}")?,
                }
                write!(
                    f,
                    ". {DROPPED} Check that the item {item} exists in the vault {VAULT}. \
                     {ACCOUNT_HELP} Then run the command again"
                )
            }
        }
    }
}

impl fmt::Display for LoginError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Claude(cause) => cause.fmt(f),
            Self::Codex(cause) => cause.fmt(f),
            Self::Refreshed => f.write_str(
                "the access token was already due a refresh, which spent this login. It was \
                 dropped",
            ),
        }
    }
}

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(cause) => cause.fmt(f),
            Self::Shape { line, column } => {
                write!(f, "not the JSON cm expects at line {line}, column {column}")
            }
            Self::Empty => f.write_str("it names no organisation"),
        }
    }
}

impl fmt::Display for AnswerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unanswered(cause) => f.write_str(&chain(cause)),
            Self::Refused(head) => head.fmt(f),
            Self::NotJson { head, cause } => {
                write!(f, "{head}: the answer is not JSON: {cause}")
            }
        }
    }
}

impl fmt::Display for Head {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {}", self.status.as_u16())?;
        match &self.retry_after {
            Some(value) => write!(f, ", Retry-After: {value}"),
            None => Ok(()),
        }
    }
}

/// reqwest's own text names the address and leaves the reason in its sources.
fn chain(error: &dyn std::error::Error) -> String {
    std::iter::successors(Some(error), |cause| cause.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

#[cfg(test)]
mod tests;
