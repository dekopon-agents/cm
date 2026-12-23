//! Weekly allowances for one loop pass. Only Codex binds a push-through to the gauge reset.

use std::cmp::Ordering;
use std::fmt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::wait::Notices;
use crate::spawn::{self, Class, Limit, Mode, Spec};

const CODEX_CEILING: f64 = 95.0;
const CLAUDE_CEILING: f64 = 90.0;
const RESET_TOLERANCE: time::Duration = time::Duration::hours(1);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Account<'a> {
    Codex,
    Claude(&'a str),
}

impl<'a> Account<'a> {
    pub(crate) fn parse(name: &'a str) -> Result<Self, AccountError> {
        if name == "codex" {
            return Ok(Self::Codex);
        }
        match name.strip_prefix("claude:") {
            Some(profile) => Self::claude(profile),
            None => Err(AccountError::InvalidAccount(name.to_owned())),
        }
    }

    pub(super) fn claude(name: &'a str) -> Result<Self, AccountError> {
        if name.is_empty() || name.eq_ignore_ascii_case("memory") || name.contains('/') {
            return Err(AccountError::InvalidProfile(name.to_owned()));
        }
        Ok(Self::Claude(name))
    }

    pub(super) fn for_harness(
        harness: &str,
        profile: Option<&'a str>,
    ) -> Result<Self, AccountError> {
        match (harness, profile) {
            ("codex-exec", _) => Ok(Self::Codex),
            ("claude-print", None) => Err(AccountError::NoProfile),
            ("claude-print", Some(name)) => Self::claude(name),
            (harness, _) => Err(AccountError::UnsupportedHarness(harness.to_owned())),
        }
    }

    fn ceiling(self) -> f64 {
        match self {
            Self::Codex => CODEX_CEILING,
            Self::Claude(_) => CLAUDE_CEILING,
        }
    }
}

impl fmt::Display for Account<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Codex => f.write_str("codex"),
            Self::Claude(profile) => write!(f, "claude:{profile}"),
        }
    }
}

pub(crate) enum AccountError {
    InvalidAccount(String),
    NoProfile,
    InvalidProfile(String),
    UnsupportedHarness(String),
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAccount(name) => {
                write!(f, "expected codex or claude:<profile>, got {name:?}")
            }
            Self::NoProfile => f.write_str("no Claude profile in settings"),
            Self::InvalidProfile(name) => write!(f, "refused Claude profile {name:?}"),
            Self::UnsupportedHarness(harness) => write!(f, "unsupported harness {harness}"),
        }
    }
}

/// Preserve the supplied time for diagnostics, including its offset and fraction.
#[derive(Debug)]
pub(super) struct ResetTime {
    text: String,
    instant: OffsetDateTime,
}

impl ResetTime {
    pub(super) fn parse(text: &str) -> Result<Self, TimeError> {
        // The time crate also accepts a date/time separator outside the RFC 3339 grammar.
        if !matches!(text.as_bytes().get(10), Some(b'T' | b't')) {
            return Err(TimeError::Separator);
        }
        let instant = OffsetDateTime::parse(text, &Rfc3339).map_err(TimeError::Parse)?;
        Ok(Self {
            text: text.to_owned(),
            instant,
        })
    }

    fn reached(&self, now: OffsetDateTime) -> bool {
        // A nonzero fraction beyond nanoseconds puts the cutoff just after this instant.
        now > self.instant || (now == self.instant && self.fraction().len() <= 9)
    }

    pub(super) fn is_after(&self, limit: OffsetDateTime) -> bool {
        self.instant > limit
    }

    fn too_far_from(&self, reset: &Self) -> bool {
        let difference = self.instant - reset.instant;
        match difference.abs().cmp(&RESET_TOLERANCE) {
            Ordering::Less => false,
            Ordering::Greater => true,
            // RFC 3339 permits more fractional digits than OffsetDateTime stores.
            Ordering::Equal if difference.is_positive() => self.fraction() > reset.fraction(),
            Ordering::Equal => reset.fraction() > self.fraction(),
        }
    }

    fn fraction(&self) -> &str {
        self.text
            .get(19..)
            .and_then(|tail| tail.strip_prefix('.'))
            .and_then(|fraction| fraction.split(|c: char| !c.is_ascii_digit()).next())
            .unwrap_or_default()
            .trim_end_matches('0')
    }
}

impl fmt::Display for ResetTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// An owner's own reading of a weekly gauge, for when codexbar cannot read it.
pub(super) struct Override {
    pub(super) used: f64,
    pub(super) until: ResetTime,
}

impl Override {
    pub(super) fn standing(&self, account: Account<'_>, now: OffsetDateTime) -> Standing<'_> {
        if self.until.reached(now) {
            Standing::Ended(self)
        } else if self.used < account.ceiling() {
            Standing::BelowCeiling(self)
        } else {
            Standing::AtCeiling(self)
        }
    }
}

impl fmt::Display for Override {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}% until {}", self.used, self.until)
    }
}

/// What an account's `gauge_override` is worth now. Only `BelowCeiling` allows a start.
#[derive(Clone, Copy)]
pub(super) enum Standing<'a> {
    Absent,
    BelowCeiling(&'a Override),
    AtCeiling(&'a Override),
    Ended(&'a Override),
}

#[derive(Debug)]
pub(super) enum TimeError {
    Separator,
    Parse(time::error::Parse),
}

impl fmt::Display for TimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Separator => f.write_str("expected T between the date and time"),
            Self::Parse(error) => error.fmt(f),
        }
    }
}

enum NoReset {
    Missing,
    Invalid(TimeError),
    NotString,
    GaugeUnread,
}

impl fmt::Display for NoReset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("codexbar gave no resetsAt"),
            Self::Invalid(error) => write!(f, "invalid resetsAt: {error}"),
            Self::NotString => f.write_str("resetsAt is not a time string"),
            Self::GaugeUnread => f.write_str("the gauge was not read"),
        }
    }
}

enum Hold<'a> {
    Lapsed(&'a ResetTime),
    GaugeUnread,
    NoReset(&'a NoReset),
    DifferentWeek {
        until: &'a ResetTime,
        reset: &'a ResetTime,
    },
    ResetPassed(&'a ResetTime),
}

impl fmt::Display for Hold<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lapsed(until) => write!(f, "the entry lapsed at {until}"),
            Self::GaugeUnread => f.write_str("the gauge was not read"),
            Self::NoReset(why) => write!(f, "no reset is known ({why})"),
            Self::DifferentWeek { until, reset } => {
                write!(
                    f,
                    "until {until} is more than one hour from the reported reset {reset}"
                )
            }
            Self::ResetPassed(reset) => write!(f, "the weekly reset has passed ({reset})"),
        }
    }
}

fn check<'a>(
    account: Account<'_>,
    until: &'a ResetTime,
    reading: &'a Result<Reading, Box<Unread>>,
    now: OffsetDateTime,
) -> Result<(), Hold<'a>> {
    match (account, reading) {
        (Account::Claude(_), Err(_)) => Err(Hold::GaugeUnread),
        (Account::Claude(_), Ok(_)) if until.reached(now) => Err(Hold::Lapsed(until)),
        (Account::Claude(_), Ok(_)) => Ok(()),
        (Account::Codex, reading) => {
            let reset = match reading {
                Ok(value) => value.reset.as_ref(),
                Err(_) => Err(&NoReset::GaugeUnread),
            };
            check_codex(until, reset, now.unix_timestamp())
        }
    }
}

fn check_codex<'a>(
    until: &'a ResetTime,
    reset: Result<&'a ResetTime, &'a NoReset>,
    now: i64,
) -> Result<(), Hold<'a>> {
    // Codex enforces both boundaries at the start of the whole second.
    if now >= until.instant.unix_timestamp() {
        return Err(Hold::Lapsed(until));
    }
    let reset = reset.map_err(Hold::NoReset)?;
    if until.too_far_from(reset) {
        return Err(Hold::DifferentWeek { until, reset });
    }
    if now >= reset.instant.unix_timestamp() {
        return Err(Hold::ResetPassed(reset));
    }
    Ok(())
}

/// Only real readings can lift a vendor hold. The weekly ceiling remains independent.
#[derive(Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
pub(super) struct Windows {
    pub(super) primary: Window,
    pub(super) weekly: Window,
}

#[derive(Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
pub(super) enum Window {
    #[default]
    Unknown,
    BelowLimit,
    Full(Option<SystemTime>),
}

impl Window {
    pub(super) fn with_full(self, reading: Self) -> Self {
        match (self, reading) {
            (Self::Full(old), Self::Full(new)) => Self::Full(old.max(new)),
            (_, Self::Full(_)) => reading,
            _ => self,
        }
    }

    fn after_retry(self, first: Self) -> Self {
        match self {
            Self::BelowLimit => self,
            _ => self.with_full(first),
        }
    }

    fn read(used: Option<f64>, reset: &Result<ResetTime, NoReset>) -> Self {
        match used {
            None => Self::Unknown,
            Some(n) if n < 100.0 => Self::BelowLimit,
            Some(_) => Self::Full(match reset {
                Ok(time) => Some(SystemTime::from(time.instant)),
                Err(error) => {
                    tracing::debug!(%error, "no reset for full usage window");
                    None
                }
            }),
        }
    }
}

struct Reading {
    windows: Windows,
    used: f64,
    reset: Result<ResetTime, NoReset>,
}

impl Reading {
    fn from_json(stdout: &[u8]) -> Result<Self, ReadError> {
        let value: Value = serde_json::from_slice(stdout).map_err(ReadError::Json)?;
        let usage = value
            .as_array()
            .and_then(|providers| providers.first())
            .map(|provider| &provider["usage"])
            .ok_or(ReadError::MissingPercentage(Window::Unknown))?;
        let weekly = &usage["secondary"];
        let used = weekly["usedPercent"].as_f64();
        let reset = |window: &Value| match &window["resetsAt"] {
            Value::Null => Err(NoReset::Missing),
            Value::String(text) => ResetTime::parse(text).map_err(NoReset::Invalid),
            _ => Err(NoReset::NotString),
        };
        let primary = &usage["primary"];
        let primary = Window::read(primary["usedPercent"].as_f64(), &reset(primary));
        // The primary still matters if a weekly override permits the start.
        let used = used.ok_or(ReadError::MissingPercentage(primary))?;
        let reset = reset(weekly);
        let windows = Windows {
            primary,
            weekly: Window::read(Some(used), &reset),
        };
        Ok(Self {
            used,
            reset,
            windows,
        })
    }
}

enum ReadError {
    Exit(ExitStatus),
    Json(serde_json::Error),
    MissingPercentage(Window),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exit(status) => write!(f, "codexbar exited with {status}"),
            Self::Json(error) => write!(f, "invalid codexbar JSON: {error}"),
            Self::MissingPercentage(_) => f.write_str("no number at usage.secondary.usedPercent"),
        }
    }
}

enum Failure {
    Run(spawn::Failure),
    Answer { why: ReadError, stderr: Vec<u8> },
}

impl Failure {
    fn primary(&self) -> Window {
        match self {
            Self::Answer {
                why: ReadError::MissingPercentage(primary),
                ..
            } => *primary,
            _ => Window::Unknown,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Run(spawn::Failure::CouldNotStart { cause, .. }) => {
                write!(f, "could not run codexbar: {cause}")
            }
            Self::Run(spawn::Failure::TimedOut {
                limit: Limit::Run { effective, .. },
                stderr,
                cleanup,
                ..
            }) => {
                write!(
                    f,
                    "codexbar passed its {}-second deadline (stderr {:?})",
                    effective.as_secs(),
                    String::from_utf8_lossy(stderr).trim()
                )?;
                for error in cleanup {
                    write!(f, ". Could not clean up codexbar ({error})")?;
                }
                Ok(())
            }
            Self::Run(error @ spawn::Failure::Broke { .. }) => {
                write!(f, "could not read codexbar: {error}")
            }
            Self::Answer { why, stderr } => {
                write!(
                    f,
                    "{why} (stderr {:?})",
                    String::from_utf8_lossy(stderr).trim()
                )
            }
        }
    }
}

fn read(profile_dir: Option<&Path>) -> Result<Reading, Failure> {
    let mut command = Spec::new("codexbar");
    let args: &[_] = match profile_dir {
        None => {
            command.env_remove("CLAUDE_CONFIG_DIR");
            &["usage", "--provider", "codex", "--json"]
        }
        Some(dir) => {
            command.env("CLAUDE_CONFIG_DIR", dir);
            &["usage", "--provider", "claude", "--source", "cli", "--json"]
        }
    };
    let out = command
        .args(args.iter().copied())
        .start(
            &format!("codexbar {}", args.join(" ")),
            Mode::run(Class::Gauge),
        )
        .map_err(Failure::Run)?;
    let reading = match out.status.success() {
        true => Reading::from_json(&out.stdout),
        false => Err(ReadError::Exit(out.status)),
    };
    reading.map_err(|why| Failure::Answer {
        why,
        stderr: out.stderr,
    })
}

struct Unread {
    first: Failure,
    retry: Failure,
}

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}. On retry: {}", self.first, self.retry)
    }
}

pub(super) struct Gate<'o> {
    pub(super) windows: Windows,
    state: State,
    // Consulted only while the gauge is unread.
    gauge_override: Option<&'o Override>,
    command: &'static str,
}

pub(super) enum Permission<'a, 'o> {
    Start,
    /// Below the ceiling by the owner's reading, with the gauge unread.
    Override(&'o Override),
    PushThrough(&'a ResetTime),
    Hold,
}

enum State {
    BelowCeiling,
    AtCeiling {
        reading: Result<Reading, Box<Unread>>,
        announced: bool,
    },
    Held {
        detail: String,
        read: bool,
    },
}

impl<'o> Gate<'o> {
    pub(super) async fn read(
        account: Account<'_>,
        profile_dir: Option<&Path>,
        gauge_override: Option<&'o Override>,
        notices: &mut Notices,
        interrupted: impl Future<Output = bool>,
    ) -> Option<Self> {
        let first = read(profile_dir);
        if let Err(error) = &first
            && interrupted.await
        {
            tracing::debug!(%account, %error, "weekly gauge retry interrupted");
            return None;
        }
        let reading = Self::retry(account, profile_dir, first);
        let gate = Self::new("cm run", account, reading, gauge_override);
        notices.gauge(
            account,
            gate.unread()
                .map(|error| (error, gate.standing(account, OffsetDateTime::now_utc()))),
        );
        Some(gate)
    }

    pub(super) fn manual(
        account: Account<'_>,
        profile_dir: Option<&Path>,
        gauge_override: Option<&'o Override>,
    ) -> Self {
        let reading = Self::retry(account, profile_dir, read(profile_dir));
        Self::new("cm work", account, reading, gauge_override)
    }

    fn retry(
        account: Account<'_>,
        profile_dir: Option<&Path>,
        first: Result<Reading, Failure>,
    ) -> Result<Reading, Box<Unread>> {
        first.or_else(|first| {
            tracing::debug!(%account, error = %first, "retrying weekly gauge");
            match read(profile_dir) {
                Ok(mut retry) => {
                    retry.windows.primary = retry.windows.primary.after_retry(first.primary());
                    Ok(retry)
                }
                Err(retry) => Err(Box::new(Unread { first, retry })),
            }
        })
    }

    fn new(
        command: &'static str,
        account: Account<'_>,
        reading: Result<Reading, Box<Unread>>,
        gauge_override: Option<&'o Override>,
    ) -> Self {
        tracing::debug!(
            account = %account,
            ceiling = account.ceiling(),
            used_percent = reading.as_ref().ok().map(|value| value.used),
            reset = reading.as_ref().ok().and_then(|value| value.reset.as_ref().ok()).map(tracing::field::display),
            unread = reading.is_err(),
            "weekly gauge read"
        );
        Self {
            command,
            gauge_override,
            windows: match &reading {
                Ok(reading) => reading.windows,
                Err(unread) => Windows {
                    primary: unread.retry.primary().after_retry(unread.first.primary()),
                    weekly: Window::Unknown,
                },
            },
            state: if reading
                .as_ref()
                .is_ok_and(|reading| reading.used < account.ceiling())
            {
                State::BelowCeiling
            } else {
                State::AtCeiling {
                    reading,
                    announced: false,
                }
            },
        }
    }

    fn unread(&self) -> Option<&Unread> {
        match &self.state {
            State::AtCeiling {
                reading: Err(error),
                ..
            } => Some(error),
            _ => None,
        }
    }

    fn standing(&self, account: Account<'_>, now: OffsetDateTime) -> Standing<'o> {
        self.gauge_override
            .map_or(Standing::Absent, |owner| owner.standing(account, now))
    }

    pub(super) fn ceiling_hold(&self) -> Option<&str> {
        match &self.state {
            State::Held { detail, read: true } => Some(detail),
            _ => None,
        }
    }

    pub(super) fn hold(&self) -> Option<&str> {
        match &self.state {
            State::Held { detail, .. } => Some(detail),
            _ => None,
        }
    }

    pub(super) fn permission<'a>(
        &mut self,
        account: Account<'_>,
        until: Option<&'a ResetTime>,
        now: OffsetDateTime,
    ) -> Permission<'a, 'o> {
        let reading = match &self.state {
            State::BelowCeiling => return Permission::Start,
            State::AtCeiling { reading, .. } => reading,
            State::Held { .. } => return Permission::Hold,
        };
        let usage = match reading {
            Ok(value) => match &value.reset {
                Ok(reset) => format!("{}% weekly, reset {reset}", value.used),
                Err(why) => format!("{}% weekly, {why}", value.used),
            },
            Err(error) => {
                let refused = match self.standing(account, now) {
                    Standing::BelowCeiling(owner) => return Permission::Override(owner),
                    Standing::Absent => String::new(),
                    Standing::AtCeiling(owner) => format!(", gauge_override {owner}"),
                    Standing::Ended(owner) => {
                        format!(", gauge_override ended at {}", owner.until)
                    }
                };
                format!("weekly gauge unread: {error}{refused}")
            }
        };
        let refusal = match until {
            Some(until) => match check(account, until, reading, now) {
                Ok(()) => return Permission::PushThrough(until),
                Err(reason) => format!(". push_through until {until} refused ({reason})"),
            },
            None => String::new(),
        };
        let ceiling = account.ceiling();
        self.state = State::Held {
            detail: format!("{usage}, ceiling {ceiling}%{refusal}"),
            read: reading.is_ok(),
        };
        Permission::Hold
    }

    pub(super) fn announce(&mut self, account: Account<'_>, until: &ResetTime) {
        if let State::AtCeiling { announced, .. } = &mut self.state
            && !std::mem::replace(announced, true)
        {
            let command = self.command;
            super::logging::diagnostic!(
                account = account.to_string(),
                "{command}: {account} pushed through (push_through until {until})"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_push_through_ends_exactly_at_until_without_a_reset() {
        let account = Account::Claude("example");
        let tick = time::Duration::nanoseconds(1);
        let noon = ResetTime::parse("2026-12-14T12:00:00Z").unwrap().instant;
        let half = noon + time::Duration::milliseconds(500);
        for (text, boundary) in [
            ("2026-12-14T12:00:00Z", noon),
            ("2026-12-14T07:00:00.5000000000-05:00", half),
            ("2026-12-14T12:00:00.5000000001Z", half + tick),
        ] {
            let until = ResetTime::parse(text).unwrap();
            for now in [boundary - tick, boundary, boundary + tick] {
                let reading = Reading {
                    windows: Windows::default(),
                    used: 99.0,
                    reset: Err(NoReset::Missing),
                };
                let mut gate = Gate::new("cm run", account, Ok(reading), None);
                let permission = gate.permission(account, Some(&until), now);
                if now < boundary {
                    assert!(matches!(permission, Permission::PushThrough(_)), "{text}");
                } else {
                    assert!(matches!(permission, Permission::Hold), "{text}");
                    assert!(gate.hold().unwrap().contains("entry lapsed"));
                }
            }
        }
    }

    #[test]
    fn an_override_stands_in_below_the_ceiling_and_before_until_only() {
        let unread = || Failure::Answer {
            why: ReadError::MissingPercentage(Window::Unknown),
            stderr: Vec::new(),
        };
        let tick = time::Duration::nanoseconds(1);
        for (account, ceiling) in [
            (Account::Codex, CODEX_CEILING),
            (Account::Claude("example"), CLAUDE_CEILING),
        ] {
            for (used, ticks, starts) in [
                (0.0, -1, true),
                (ceiling - 0.01, -1, true),
                (ceiling, -1, false),
                (100.0, -1, false),
                (0.0, 0, false),
                (0.0, 1, false),
            ] {
                let owner = Override {
                    used,
                    until: ResetTime::parse("2026-12-14T12:00:00Z").unwrap(),
                };
                let pushed = ResetTime::parse("2026-12-14T13:00:00Z").unwrap();
                let now = owner.until.instant + tick * ticks;
                let reading = Err(Box::new(Unread {
                    first: unread(),
                    retry: unread(),
                }));
                let mut gate = Gate::new("cm run", account, reading, Some(&owner));
                let permission = gate.permission(account, Some(&pushed), now);
                if starts {
                    assert!(matches!(permission, Permission::Override(_)), "{used}");
                } else {
                    assert!(matches!(permission, Permission::Hold), "{used} {ticks}");
                    let hold = gate.hold().unwrap();
                    assert!(hold.contains("gauge_override"), "{hold}");
                    assert!(hold.contains("push_through"), "{hold}");
                }
            }
        }
    }

    #[test]
    fn the_earlier_boundary_holds_at_the_whole_second() {
        for (until, reset, reason) in [
            (
                "2026-12-14T12:00:00Z",
                "2026-12-14T12:30:00Z",
                "entry lapsed",
            ),
            (
                "2026-12-14T12:30:00Z",
                "2026-12-14T12:00:00Z",
                "weekly reset has passed",
            ),
            (
                "2026-12-14T12:00:00.500Z",
                "2026-12-14T12:30:00Z",
                "entry lapsed",
            ),
            (
                "2026-12-14T12:30:00Z",
                "2026-12-14T12:00:00.500Z",
                "weekly reset has passed",
            ),
            (
                "2026-12-14T07:00:00.500-05:00",
                "2026-12-14T12:30:00Z",
                "entry lapsed",
            ),
        ] {
            let until = ResetTime::parse(until).unwrap();
            let reset = ResetTime::parse(reset).unwrap();
            let earlier = if until.instant < reset.instant {
                &until
            } else {
                &reset
            };
            let boundary = earlier.instant.unix_timestamp();
            assert!(check_codex(&until, Ok(&reset), boundary - 1).is_ok());
            for now in [boundary, boundary + 1] {
                let line = match check_codex(&until, Ok(&reset), now) {
                    Ok(()) => panic!("authorized a start after the earlier boundary {earlier}"),
                    Err(hold) => hold.to_string(),
                };
                assert!(
                    line.contains(reason) && line.contains(&earlier.text),
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn refusal_reason_follows_the_documented_precedence() {
        let reset = ResetTime::parse("2026-12-14T12:00:00.500Z").unwrap();
        let now = reset.instant.unix_timestamp();
        let lapsed = ResetTime::parse("2026-12-14T12:00:00.900Z").unwrap();
        let wrong_week = ResetTime::parse("2026-12-14T13:00:00.501Z").unwrap();
        let within_an_hour = ResetTime::parse("2026-12-14T14:00:00.500+01:00").unwrap();
        assert!(matches!(
            check_codex(&lapsed, Err(&NoReset::Missing), now),
            Err(Hold::Lapsed(_))
        ));
        assert!(matches!(
            check_codex(&wrong_week, Err(&NoReset::Missing), now),
            Err(Hold::NoReset(_))
        ));
        assert!(matches!(
            check_codex(&wrong_week, Ok(&reset), now),
            Err(Hold::DifferentWeek { .. })
        ));
        assert!(check_codex(&within_an_hour, Ok(&reset), now - 1).is_ok());
        assert!(matches!(
            check_codex(&within_an_hour, Ok(&reset), now),
            Err(Hold::ResetPassed(_))
        ));
    }

    #[test]
    fn subsecond_precision_applies_to_the_one_hour_tolerance() {
        let reset = ResetTime::parse("2026-12-14T12:00:00.5000000001Z").unwrap();
        for (until, too_far) in [
            ("2026-12-14T13:00:00.5000000001Z", false),
            ("2026-12-14T13:00:00.5000000002Z", true),
            ("2026-12-14T11:00:00.500000000100Z", false),
            ("2026-12-14T11:00:00.5000000000Z", true),
        ] {
            assert_eq!(
                ResetTime::parse(until).unwrap().too_far_from(&reset),
                too_far
            );
        }
    }
}
