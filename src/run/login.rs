//! The vendor alone can confirm a sign-out or clear one. Never print its output,
//! credential fields, or deserialization errors (which can include field values).

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{Account, stamp};
use crate::spawn::{Class, Mode, Spec};

#[allow(unsafe_code)]
fn hostname() -> String {
    let mut name = [0u8; 256];
    // SAFETY: name is writable for exactly the length passed. Some systems
    // omit the terminator on truncation, so only inspect bytes in the buffer.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len()) } != 0 {
        tracing::debug!(error = %std::io::Error::last_os_error(), "cannot read hostname");
        return "this host".into();
    }
    let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
    String::from_utf8_lossy(&name[..end]).into_owned()
}

pub(crate) fn report_sign_out(name: &str) {
    match Account::parse(name) {
        Ok(account) => eprintln!("cm: {account} {}", account.signed_out()),
        Err(error) => eprintln!("cm: signed out ({error})"),
    }
}

impl Account<'_> {
    fn command(self) -> String {
        match self {
            Self::Claude(profile) => format!(
                "CLAUDE_CONFIG_DIR=~/.claude-{} claude auth login",
                crate::work::shell_word(profile)
            ),
            Self::Codex => "codex login --device-auth".into(),
        }
    }

    pub(crate) fn signed_out(self) -> String {
        format!("signed out on {}. Run {}", hostname(), self.command())
    }

    fn warning(self, end: i64) -> String {
        format!(
            "login expires at {} on {}. Run {}",
            stamp(end as u64),
            hostname(),
            self.command()
        )
    }
}

pub(super) enum Status {
    SignedOut,
    SignedIn,
    Unknown,
}

pub(super) struct Probe {
    pub(super) status: Status,
    end: Option<i64>,
}

impl Probe {
    pub(super) fn after_read(dir: Option<&Path>, failed: bool) -> Self {
        // Claude can also tell us when a healthy login will expire.
        if failed || dir.is_some() {
            Self::ask(dir)
        } else {
            Self {
                status: Status::Unknown,
                end: None,
            }
        }
    }

    pub(super) fn ask(dir: Option<&Path>) -> Self {
        let answer = match dir {
            Some(dir) => Spec::new("claude")
                .env("CLAUDE_CONFIG_DIR", dir)
                .args(["auth", "status"])
                .start("claude auth status", Mode::run(Class::Gauge)),
            None => Spec::new("codex")
                .env_remove("CLAUDE_CONFIG_DIR")
                .args(["login", "status"])
                .start("codex login status", Mode::run(Class::Gauge)),
        };
        let mut end = None;
        let status = match answer {
            Err(error) => {
                tracing::debug!(%error, "login status unavailable");
                Status::Unknown
            }
            Ok(out) if dir.is_none() => {
                // Codex writes its status to stderr. Accept stdout too, but
                // never treat a quotation or part of a diagnostic as status.
                let line = match (out.stdout.trim_ascii(), out.stderr.trim_ascii()) {
                    (line, []) | ([], line) => line,
                    _ => &[][..],
                };
                match (out.status.code(), line) {
                    (Some(1), b"Not logged in") => Status::SignedOut,
                    (Some(0), b"Logged in") => Status::SignedIn,
                    (Some(0), line)
                        if line.starts_with(b"Logged in using ") && !line.contains(&b'\n') =>
                    {
                        Status::SignedIn
                    }
                    _ => Status::Unknown,
                }
            }
            Ok(out) => {
                let json = private_json(&out.stdout);
                end = json.get("loginExpiresAt").and_then(expiry);
                match (out.status.code(), json["loggedIn"].as_bool()) {
                    (Some(0 | 1), Some(false)) => Status::SignedOut,
                    (Some(0), Some(true)) => Status::SignedIn,
                    _ => Status::Unknown,
                }
            }
        };
        Self {
            status,
            end: end.or_else(|| dir.and_then(file_expiry)),
        }
    }

    fn soon(&self) -> Option<i64> {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        self.end.filter(|end| now < *end && *end <= now + 3 * 86400)
    }

    pub(super) fn warn(&self, account: Account<'_>) {
        if let Some(end) = self.soon() {
            eprintln!("cm: {account} {}", account.warning(end));
        }
    }
}

fn private_json(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or_else(|error| {
        tracing::debug!(kind = ?error.classify(), "unreadable login JSON");
        Value::Null
    })
}

fn file_expiry(dir: &Path) -> Option<i64> {
    match std::fs::read(dir.join(".credentials.json")) {
        Ok(bytes) => expiry(&private_json(&bytes)["claudeAiOauth"]["refreshTokenExpiresAt"]),
        Err(error) => {
            tracing::debug!(kind = ?error.kind(), "no readable login file");
            None
        }
    }
}

fn expiry(value: &Value) -> Option<i64> {
    if let Some(text) = value.as_str() {
        return OffsetDateTime::parse(text, &Rfc3339)
            .map(|date| date.unix_timestamp())
            .inspect_err(|_| tracing::debug!("invalid login expiry date"))
            .ok();
    }
    // Credential timestamps are commonly milliseconds since the Unix epoch.
    value
        .as_i64()
        .map(|n| if n >= 100_000_000_000 { n / 1000 } else { n })
}

#[derive(Deserialize, Serialize, PartialEq)]
enum Notice {
    SignedOut,
    Expiring(i64),
}

/// One notice across passes and loop restarts, including concurrent worker refusals.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct Logins {
    notices: BTreeMap<String, Notice>,
    last_claude: Option<String>,
    #[serde(skip)]
    changed: bool,
}

impl Logins {
    pub(super) fn switched(&mut self, profile: &str) -> Option<String> {
        if self.last_claude.as_deref() == Some(profile) {
            return None;
        }
        self.changed = true;
        self.last_claude.replace(profile.to_owned())
    }

    pub(super) fn signed_out(&self, account: &str) -> bool {
        matches!(self.notices.get(account), Some(Notice::SignedOut))
    }

    pub(super) fn missing(&self) -> Vec<String> {
        self.notices
            .keys()
            .filter(|name| self.signed_out(name))
            .cloned()
            .collect()
    }

    pub(super) fn observe(&mut self, account: Account<'_>, probe: &Probe) {
        let key = account.to_string();
        if matches!(probe.status, Status::SignedOut) {
            self.refused(account);
            return;
        }
        if self.signed_out(&key) {
            if !matches!(probe.status, Status::SignedIn) {
                return;
            }
            self.notices.remove(&key);
            self.changed = true;
            tracing::info!("cm run: {account} signed in again on {}", hostname());
        }
        if let Some(end) = probe.soon()
            && self.notices.get(&key) != Some(&Notice::Expiring(end))
        {
            tracing::info!("cm run: owner note: {account} {}", account.warning(end));
            self.notices.insert(key, Notice::Expiring(end));
            self.changed = true;
        }
    }

    pub(super) fn refused(&mut self, account: Account<'_>) {
        let key = account.to_string();
        if !self.signed_out(&key) {
            tracing::info!("cm run: owner note: {account} {}", account.signed_out());
            self.notices.insert(key, Notice::SignedOut);
            self.changed = true;
        }
    }

    pub(super) fn save(&mut self, path: &Path) -> Result<(), crate::error::Error> {
        if self.changed {
            crate::setup::write(path, self)?;
            self.changed = false;
        }
        Ok(())
    }
}
