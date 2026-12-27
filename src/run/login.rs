//! The vendor alone can confirm a sign-out or clear one. Never print its output,
//! credential fields, or deserialization errors (which can include field values).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::{Account, stamp};
use crate::spawn::{Class, Mode, Spec};

const DAY: i64 = 86400;
const WARNING: i64 = 3 * DAY;

#[allow(
    unsafe_code,
    reason = "the standard library does not expose gethostname"
)]
pub(super) fn hostname() -> String {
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
    // A known end, before and after the warning respectively.
    Upcoming(i64),
    Expiring(i64),
    // Try an idle profile with no known end again tomorrow.
    CheckAt(i64),
}

/// One notice across passes and loop restarts, including concurrent worker refusals.
#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Logins {
    #[serde(skip)]
    pub(super) samples: BTreeMap<String, Sample>,
    // A loop reloads Logins at each pass, dropping this pass's failed probes.
    #[serde(skip)]
    pub(super) unread: BTreeSet<String>,
    // A manual run can work several cards. Its refusals outlive the sample cache.
    #[serde(skip)]
    pub(super) usage: BTreeMap<String, SystemTime>,
    // A standalone command can confirm recovery before the loop next runs.
    #[serde(skip)]
    pub(super) cleared: BTreeMap<String, BTreeSet<super::refusal::SignOut>>,
    #[serde(skip)]
    pub(super) clean: BTreeMap<String, SystemTime>,
    notices: BTreeMap<String, Notice>,
    last_claude: Option<String>,
    #[serde(skip)]
    changed: bool,
}

pub(super) struct Sample {
    pub(super) taken: std::time::SystemTime,
    pub(super) reading: crate::api::types::QuotaSample,
}

impl Logins {
    pub(super) fn started(&mut self, account: Account<'_>) {
        if let Account::Claude(profile) = account
            && self.last_claude.as_deref() != Some(profile)
        {
            self.last_claude = Some(profile.to_owned());
            self.changed = true;
        }
    }

    pub(super) fn switch<'a>(
        &self,
        account: Account<'_>,
        mut listed: impl Iterator<Item = Account<'a>>,
        held: impl FnOnce(Account<'a>) -> Option<String>,
    ) -> Option<String> {
        let Account::Claude(profile) = account else {
            return None;
        };
        let last = self
            .last_claude
            .as_deref()
            .filter(|last| *last != profile)?;
        let previous = Account::Claude(last);
        let reason = match listed.find(|old| *old == previous) {
            None => format!("{previous} is not listed for this work"),
            Some(_) if self.signed_out(&previous.to_string()) => format!("{previous} signed out"),
            Some(old) => match held(old) {
                Some(why) => format!("{previous} {why}"),
                None => format!("{account} comes first among available profiles"),
            },
        };
        Some(format!(
            "switched from {previous} to {account} because {reason}"
        ))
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

    /// Gauges check busy profiles. Check the rest when first configured and
    /// when their warning comes due, even if no work needs that login.
    pub(super) fn due(&self, account: Account<'_>) -> bool {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        match self.notices.get(&account.to_string()) {
            Some(Notice::SignedOut) => false, // already checked before the pass
            Some(Notice::Upcoming(end)) => *end <= now + WARNING,
            Some(Notice::Expiring(at) | Notice::CheckAt(at)) => *at <= now,
            None => true,
        }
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
            if tracing::Span::current().is_none() {
                eprintln!("cm: {account} signed in again on {}", hostname());
            } else {
                tracing::info!("cm run: {account} signed in again on {}", hostname());
            }
        }
        if account == Account::Codex {
            return;
        }
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let before = self.notices.get(&key);
        // A failed status check must not forget a previously reported end.
        let end = probe.end.or(match before {
            Some(Notice::Upcoming(end) | Notice::Expiring(end))
                if matches!(probe.status, Status::Unknown) =>
            {
                Some(*end)
            }
            _ => None,
        });
        let next = match end {
            Some(end) if end > now + WARNING => Notice::Upcoming(end),
            Some(end) if end > now => {
                if before != Some(&Notice::Expiring(end)) {
                    if tracing::Span::current().is_none() {
                        eprintln!("cm: {account} {}", account.warning(end));
                    } else {
                        tracing::info!("cm run: owner note: {account} {}", account.warning(end));
                    }
                }
                Notice::Expiring(end)
            }
            _ if matches!(before, Some(Notice::CheckAt(at)) if *at > now) => return,
            _ => Notice::CheckAt(now + DAY),
        };
        if before != Some(&next) {
            self.notices.insert(key, next);
            self.changed = true;
        }
    }

    pub(crate) fn worker_refused(&mut self, name: &str, refusal: &crate::harness::Refusal) {
        match refusal {
            crate::harness::Refusal::SignedOut => self.worker_signed_out(name),
            crate::harness::Refusal::Usage(_) => {
                self.usage.insert(name.to_owned(), SystemTime::now());
            }
        }
    }

    pub(crate) fn worker_signed_out(&mut self, name: &str) {
        match Account::parse(name) {
            Ok(account) if !self.signed_out(name) => {
                self.refused(account);
                eprintln!("cm: {account} {}", account.signed_out());
            }
            Ok(_) => {}
            Err(error) => eprintln!("cm: signed out ({error})"),
        }
    }

    pub(super) fn refused(&mut self, account: Account<'_>) {
        let key = account.to_string();
        self.samples.remove(&key);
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
