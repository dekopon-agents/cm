//! Account allowances for one loop pass. Only Codex binds a push-through to the gauge reset.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;
use std::process::ExitStatus;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use super::login::{Probe, Status};
use super::wait::Notices;
use crate::spawn::{self, Class, Limit, Mode, Spec};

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

    /// The accounts a lane or an adjudicator's kit may start on, first choice first, with
    /// every problem in how they are named. Codex has one account and ignores `profiles`.
    pub(super) fn listed(
        harness: &str,
        profiles: Option<&'a [String]>,
    ) -> (Vec<Self>, Vec<AccountError>) {
        match harness {
            "claude-print" => {}
            "codex-exec" => return (vec![Self::Codex], Vec::new()),
            _ => {
                return (
                    Vec::new(),
                    vec![AccountError::UnsupportedHarness(harness.to_owned())],
                );
            }
        }
        let mut problems = Vec::new();
        match profiles {
            None => problems.push(AccountError::NoProfile),
            Some([]) => problems.push(AccountError::EmptyList),
            Some(_) => {}
        }
        let mut seen = BTreeSet::new();
        let mut repeated = BTreeSet::new();
        let mut accounts = Vec::new();
        for name in profiles.into_iter().flatten().map(String::as_str) {
            if !seen.insert(name) {
                if repeated.insert(name) {
                    problems.push(AccountError::RepeatedProfile(name.to_owned()));
                }
                continue;
            }
            match Self::claude(name) {
                Ok(account) => accounts.push(account),
                Err(error) => problems.push(error),
            }
        }
        (accounts, problems)
    }
}

/// What an account allows a start now.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Allows {
    /// Below its ceilings, or unread with an override standing in.
    Room,
    /// At its weekly ceiling, with a live push-through.
    PushThrough,
    Nothing,
}

impl From<Permission<'_, '_>> for Allows {
    fn from(permission: Permission<'_, '_>) -> Self {
        match permission {
            Permission::Start | Permission::Override(_) => Self::Room,
            Permission::PushThrough(_) => Self::PushThrough,
            Permission::Hold => Self::Nothing,
        }
    }
}

pub(super) enum Next<'l, L> {
    Read(&'l L),
    Start(&'l L),
    Held,
}

/// The order of preference, for every start: the first listed account with room, and only
/// when none has any, the first a push-through lets start. `seen` is what the accounts read
/// so far allow, in the list's order, so a later one is read only when it is needed.
pub(super) fn next<'l, L>(listed: &'l [L], seen: &[Allows]) -> Next<'l, L> {
    let first = |allows| {
        let mut accounts = listed.iter().zip(seen);
        accounts.find_map(|(account, seen)| (*seen == allows).then_some(account))
    };
    if let Some(account) = first(Allows::Room) {
        Next::Start(account)
    } else if let Some(account) = listed.get(seen.len()) {
        Next::Read(account)
    } else {
        first(Allows::PushThrough).map_or(Next::Held, Next::Start)
    }
}

/// Why an account starts nothing.
pub(super) enum Why<'a> {
    SignedOut,
    Refused,
    Gauge(&'a Held),
}

impl fmt::Display for Why<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SignedOut => f.write_str("signed out"),
            Self::Refused => f.write_str("the vendor refused: usage limit"),
            Self::Gauge(held) => held.fmt(f),
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Reserve {
    pub(super) five_hour: f64,
    pub(super) weekly: Option<f64>,
}

impl Reserve {
    pub(super) fn weekly_ceiling(self, account: Account<'_>) -> Ceiling {
        Ceiling::from_reserve(self.weekly.unwrap_or(match account {
            Account::Codex => 5.0,
            Account::Claude(_) => 10.0,
        }))
    }
}

pub(super) struct Ceiling(f64);

impl Ceiling {
    fn from_reserve(reserve: f64) -> Self {
        Self(100.0 - reserve)
    }

    fn reached(&self, used: f64) -> bool {
        // Subtraction can put a decimal boundary just above the reading
        // (100 - 66.6 versus 33.4). Hold on the safe side of that gap.
        self.0 <= 0.0 || used >= self.0 - 1e-9
    }
}

impl fmt::Display for Ceiling {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let percent = format!("{:.9}", self.0);
        f.write_str(percent.trim_end_matches('0').trim_end_matches('.'))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Window {
    FiveHour,
    Weekly,
}

impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FiveHour => "5-hour",
            Self::Weekly => "weekly",
        })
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
    EmptyList,
    RepeatedProfile(String),
    InvalidProfile(String),
    UnsupportedHarness(String),
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAccount(name) => {
                write!(f, "expected codex or claude:<profile>, got {name:?}")
            }
            Self::NoProfile => {
                f.write_str("no Claude profile in settings: list one in profiles under [run]")
            }
            Self::EmptyList => f.write_str("profiles names no Claude profile"),
            Self::RepeatedProfile(name) => write!(f, "profiles names {name:?} twice"),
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
    pub(super) fn standing(&self, ceiling: &Ceiling, now: OffsetDateTime) -> Standing<'_> {
        if self.until.reached(now) {
            Standing::Ended(self)
        } else if ceiling.reached(self.used) {
            Standing::AtCeiling(self)
        } else {
            Standing::BelowCeiling(self)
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
    reading: &'a Result<Usage, Box<Unread>>,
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

/// Only real readings can lift a vendor hold. Reserves do not affect it.
#[derive(Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
pub(super) struct Windows {
    pub(super) primary: VendorWindow,
    pub(super) weekly: VendorWindow,
}

#[derive(Clone, Copy, Default, PartialEq, Deserialize, Serialize)]
pub(super) enum VendorWindow {
    #[default]
    Unknown,
    BelowLimit,
    Full(Option<SystemTime>),
}

impl VendorWindow {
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

    fn read(usage: Option<&Usage>) -> Self {
        match usage {
            None => Self::Unknown,
            Some(value) if value.used < 100.0 => Self::BelowLimit,
            Some(value) => Self::Full(match &value.reset {
                Ok(time) => Some(SystemTime::from(time.instant)),
                Err(error) => {
                    tracing::debug!(%error, "no reset for full usage window");
                    None
                }
            }),
        }
    }
}

struct Usage {
    used: f64,
    reset: Result<ResetTime, NoReset>,
}

impl Usage {
    fn parse(value: &Value) -> Option<Self> {
        let used = value["usedPercent"].as_f64()?;
        let reset = match &value["resetsAt"] {
            Value::Null => Err(NoReset::Missing),
            Value::String(text) => ResetTime::parse(text).map_err(NoReset::Invalid),
            _ => Err(NoReset::NotString),
        };
        Some(Self { used, reset })
    }

    fn detail(&self, window: Window) -> String {
        match &self.reset {
            Ok(reset) => format!("{}% {window}, reset {reset}", self.used),
            Err(why) => format!("{}% {window}, {why}", self.used),
        }
    }
}

struct Reading {
    five_hour: Option<Usage>,
    weekly: Option<Usage>,
}

impl Reading {
    fn from_json(stdout: &[u8], windows: &mut Windows) -> Result<Self, ReadError> {
        let value: Value = serde_json::from_slice(stdout).map_err(ReadError::Json)?;
        let usage = &value[0]["usage"];
        let primary = &usage["primary"];
        let secondary = &usage["secondary"];
        let short = Usage::parse(primary);
        let week = Usage::parse(secondary);
        // A vendor refusal tracks raw windows even on a partial read or when
        // the primary has no duration. Validate the whole gauge separately.
        windows.primary = VendorWindow::read(short.as_ref());
        windows.weekly = VendorWindow::read(week.as_ref());

        let five_hour = (primary["windowMinutes"].as_f64() == Some(300.0))
            .then_some(short.ok_or(ReadError::MissingPercentage(Window::FiveHour)))
            .transpose()?;
        let weekly = (!secondary.is_null())
            .then_some(week.ok_or(ReadError::MissingPercentage(Window::Weekly)))
            .transpose()?;
        if five_hour.is_none() && weekly.is_none() {
            return Err(ReadError::NoWindows);
        }
        Ok(Self { five_hour, weekly })
    }
}

enum ReadError {
    Exit(ExitStatus),
    Json(serde_json::Error),
    NoWindows,
    MissingPercentage(Window),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exit(status) => write!(f, "codexbar exited with {status}"),
            Self::Json(error) => write!(f, "invalid codexbar JSON: {error}"),
            Self::NoWindows => {
                f.write_str("no number at usage.secondary.usedPercent and no 5-hour window")
            }
            Self::MissingPercentage(window) => {
                let key = match window {
                    Window::FiveHour => "primary",
                    Window::Weekly => "secondary",
                };
                write!(f, "no number at usage.{key}.usedPercent")
            }
        }
    }
}

enum Failure {
    Run(spawn::Failure),
    Answer { why: ReadError, stderr: Vec<u8> },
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

fn read(profile_dir: Option<&Path>, windows: &mut Windows) -> Result<Reading, Failure> {
    read_with(Spec::new("codexbar"), profile_dir, windows)
}

fn read_with(
    mut command: Spec,
    profile_dir: Option<&Path>,
    windows: &mut Windows,
) -> Result<Reading, Failure> {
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
        true => Reading::from_json(&out.stdout, windows),
        false => Err(ReadError::Exit(out.status)),
    };
    reading.map_err(|why| Failure::Answer {
        why,
        stderr: out.stderr,
    })
}

/// Operator starts share the loop's reader and ceilings. No exception for
/// push-through or an unread gauge, and no search for another login.
pub(super) enum Admission {
    Room,
    Weekly,
    FiveHour,
    Refused,
    Unread,
}

pub(super) struct OperatorReading(Option<Reading>);

pub(super) fn operator(command: Spec, dir: &Path) -> OperatorReading {
    let reading = match read_with(command, Some(dir), &mut Windows::default()) {
        Ok(reading) => Some(reading),
        Err(error) => {
            // Neither stderr nor the private JSON belongs in the supervisor log.
            match error {
                Failure::Run(e) => tracing::warn!(error = %e, "operator gauge failed"),
                Failure::Answer { why, .. } => tracing::warn!(%why, "operator gauge unread"),
            }
            None
        }
    };
    OperatorReading(reading)
}

impl OperatorReading {
    /// Apply the ceilings only after the last wait for the API. A reserve
    /// can change while codexbar or the report is in flight.
    pub(super) fn admission(
        self,
        account: Account<'_>,
        reserve: Reserve,
        report: &mut crate::api::types::OperatorReport,
    ) -> Admission {
        let week = reserve.weekly_ceiling(account);
        let short = Ceiling::from_reserve(reserve.five_hour);
        let reading = self.0;
        let window = |usage: &Usage| {
            let used_percent = usage.used;
            (0.0..=100.0)
                .contains(&used_percent)
                .then(|| crate::api::types::OperatorWindow {
                    used_percent,
                    resets_at: usage
                        .reset
                        .as_ref()
                        .ok()
                        .and_then(|r| r.instant.unix_timestamp().try_into().ok()),
                })
        };
        let weekly = reading.as_ref().and_then(|r| r.weekly.as_ref());
        let five_hour = reading.as_ref().and_then(|r| r.five_hour.as_ref());
        report.weekly = weekly.and_then(window);
        report.five_hour = five_hour.and_then(window);
        if week.reached(0.) || weekly.is_some_and(|u| week.reached(u.used)) {
            Admission::Weekly
        } else if short.reached(0.) || five_hour.is_some_and(|u| short.reached(u.used)) {
            Admission::FiveHour
        } else if reading.is_none()
            || weekly.is_some() != report.weekly.is_some()
            || five_hour.is_some() != report.five_hour.is_some()
        {
            Admission::Unread
        } else {
            Admission::Room
        }
    }
}

struct Unread {
    first: Failure,
    retry: Failure,
}

impl Unread {
    fn window(&self) -> Window {
        match &self.retry {
            Failure::Answer {
                why: ReadError::MissingPercentage(window),
                ..
            } => *window,
            // An unclassified outage uses the weekly override as before.
            _ => Window::Weekly,
        }
    }
}

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}. On retry: {}", self.first, self.retry)
    }
}

pub(super) struct Gate<'o> {
    state: State,
    weekly_ceiling: Ceiling,
    five_hour_ceiling: Ceiling,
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
    SignedOut,
    BelowCeiling,
    Weekly {
        reading: Result<Usage, Box<Unread>>,
        announced: bool,
    },
    Held(Held),
}

pub(super) struct Held {
    pub(super) window: Window,
    pub(super) detail: String,
    /// At a ceiling by a real reading, not held for want of one.
    pub(super) read: bool,
}

impl fmt::Display for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} gauge: {}", self.window, self.detail)
    }
}

impl<'o> Gate<'o> {
    pub(super) async fn read(
        account: Account<'_>,
        profile_dir: Option<&Path>,
        reserve: Reserve,
        gauge_override: Option<&'o Override>,
        notices: &mut Notices,
        interrupted: impl Future<Output = bool>,
    ) -> Option<(Self, Windows, Probe)> {
        let mut windows = Windows::default();
        let first = read(profile_dir, &mut windows);
        if let Err(error) = &first
            && interrupted.await
        {
            tracing::debug!(%account, %error, "gauge retry interrupted");
            return None;
        }
        let reading = Self::retry(account, profile_dir, first, &mut windows);
        let (gate, probe) = Self::checked(
            "cm run",
            account,
            profile_dir,
            reading,
            reserve,
            gauge_override,
        );
        if gate.signed_out() {
            return Some((gate, Windows::default(), probe));
        }
        notices.gauge(
            account,
            gate.unread().map(|error| {
                (
                    error.window(),
                    error,
                    gate.standing(OffsetDateTime::now_utc()),
                )
            }),
        );
        Some((gate, windows, probe))
    }

    pub(super) fn manual(
        history: &mut super::Logins,
        account: Account<'_>,
        profile_dir: Option<&Path>,
        reserve: Reserve,
        gauge_override: Option<&'o Override>,
    ) -> Self {
        let mut windows = Windows::default();
        let first = read(profile_dir, &mut windows);
        let reading = Self::retry(account, profile_dir, first, &mut windows);
        let (gate, probe) = Self::checked(
            "cm work",
            account,
            profile_dir,
            reading,
            reserve,
            gauge_override,
        );
        history.observe(account, &probe);
        gate
    }

    fn checked(
        command: &'static str,
        account: Account<'_>,
        profile_dir: Option<&Path>,
        reading: Result<Reading, Box<Unread>>,
        reserve: Reserve,
        gauge_override: Option<&'o Override>,
    ) -> (Self, Probe) {
        let probe = Probe::after_read(profile_dir, reading.is_err());
        let mut gate = Self::new(command, account, reading, reserve, gauge_override);
        if matches!(probe.status, Status::SignedOut) {
            gate.state = State::SignedOut;
        }
        (gate, probe)
    }

    fn retry(
        account: Account<'_>,
        profile_dir: Option<&Path>,
        first: Result<Reading, Failure>,
        windows: &mut Windows,
    ) -> Result<Reading, Box<Unread>> {
        first.or_else(|first| {
            tracing::debug!(%account, error = %first, "retrying gauge");
            let previous = std::mem::take(windows);
            let retry = read(profile_dir, windows);
            windows.primary = windows.primary.after_retry(previous.primary);
            windows.weekly = windows.weekly.after_retry(previous.weekly);
            retry.map_err(|retry| Box::new(Unread { first, retry }))
        })
    }

    fn new(
        command: &'static str,
        account: Account<'_>,
        reading: Result<Reading, Box<Unread>>,
        reserve: Reserve,
        gauge_override: Option<&'o Override>,
    ) -> Self {
        let weekly_ceiling = reserve.weekly_ceiling(account);
        let five_hour_ceiling = Ceiling::from_reserve(reserve.five_hour);
        let weekly = reading.as_ref().ok().and_then(|r| r.weekly.as_ref());
        let five_hour = reading.as_ref().ok().and_then(|r| r.five_hour.as_ref());
        tracing::debug!(
            account = %account,
            ceiling = %weekly_ceiling,
            used_percent = weekly.map(|value| value.used),
            reset = weekly.and_then(|value| value.reset.as_ref().ok()).map(tracing::field::display),
            %five_hour_ceiling,
            five_hour_used = five_hour.map(|value| value.used),
            five_hour_reset = five_hour.and_then(|value| value.reset.as_ref().ok()).map(tracing::field::display),
            unread = reading.is_err(),
            "weekly gauge read and 5-hour gauge checked"
        );
        // A weekly exception can never authorize a spent 5-hour window.
        let state = match reading {
            Ok(Reading {
                five_hour: Some(usage),
                ..
            }) if five_hour_ceiling.reached(usage.used) => State::Held(Held {
                window: Window::FiveHour,
                detail: format!(
                    "{}, ceiling {five_hour_ceiling}%",
                    usage.detail(Window::FiveHour)
                ),
                read: true,
            }),
            Ok(Reading {
                weekly: Some(usage),
                ..
            }) if weekly_ceiling.reached(usage.used) => State::Weekly {
                reading: Ok(usage),
                announced: false,
            },
            Ok(_) => State::BelowCeiling,
            Err(error) => State::Weekly {
                reading: Err(error),
                announced: false,
            },
        };
        Self {
            command,
            gauge_override,
            weekly_ceiling,
            five_hour_ceiling,
            state,
        }
    }

    fn unread(&self) -> Option<&Unread> {
        match &self.state {
            State::Weekly {
                reading: Err(error),
                ..
            } => Some(error),
            _ => None,
        }
    }

    fn standing(&self, now: OffsetDateTime) -> Standing<'o> {
        self.gauge_override.map_or(Standing::Absent, |owner| {
            owner.standing(&self.weekly_ceiling, now)
        })
    }

    pub(super) fn unread_window(&self) -> Window {
        self.unread().map_or(Window::Weekly, Unread::window)
    }

    pub(super) fn needs_push(&self) -> bool {
        matches!(self.state, State::Weekly { reading: Ok(_), .. })
    }

    pub(super) fn signed_out(&self) -> bool {
        matches!(self.state, State::SignedOut)
    }

    pub(super) fn why(&self) -> Option<Why<'_>> {
        match &self.state {
            State::SignedOut => Some(Why::SignedOut),
            State::Held(held) => Some(Why::Gauge(held)),
            _ => None,
        }
    }

    pub(super) fn ceiling_hold(&self) -> Option<&Held> {
        self.hold().filter(|held| held.read)
    }

    pub(super) fn hold(&self) -> Option<&Held> {
        match &self.state {
            State::Held(held) => Some(held),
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
            State::Weekly { reading, .. } => reading,
            State::Held(_) | State::SignedOut => return Permission::Hold,
        };
        let window = self.unread_window();
        let usage = match reading {
            Ok(value) => value.detail(Window::Weekly),
            Err(error) => {
                let refused = match self.standing(now) {
                    Standing::BelowCeiling(owner) => return Permission::Override(owner),
                    Standing::Absent => String::new(),
                    Standing::AtCeiling(owner) if window == Window::FiveHour => {
                        format!(
                            ", gauge_override {owner} at or above weekly ceiling {}%",
                            self.weekly_ceiling
                        )
                    }
                    Standing::AtCeiling(owner) => format!(", gauge_override {owner}"),
                    Standing::Ended(owner) => {
                        format!(", gauge_override ended at {}", owner.until)
                    }
                };
                format!("{window} gauge unread: {error}{refused}")
            }
        };
        let refusal = match until {
            Some(until) => match check(account, until, reading, now) {
                Ok(()) => return Permission::PushThrough(until),
                Err(reason) => format!(". push_through until {until} refused ({reason})"),
            },
            None => String::new(),
        };
        let ceiling = match window {
            Window::FiveHour => &self.five_hour_ceiling,
            Window::Weekly => &self.weekly_ceiling,
        };
        self.state = State::Held(Held {
            window,
            detail: format!("{usage}, ceiling {ceiling}%{refusal}"),
            read: reading.is_ok(),
        });
        Permission::Hold
    }

    pub(super) fn announce(&mut self, account: Account<'_>, until: &ResetTime) {
        if let State::Weekly { announced, .. } = &mut self.state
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

    use serde_json::json;

    #[test]
    fn the_order_is_room_first_then_push_through_reading_no_further_than_needed() {
        use Allows::{Nothing, PushThrough, Room};
        let at = |seen: &[Allows]| match next(&["a", "b", "c"], seen) {
            Next::Read(name) => format!("read {name}"),
            Next::Start(name) => format!("start {name}"),
            Next::Held => "held".to_owned(),
        };
        for (seen, expected) in [
            (&[][..], "read a"),
            (&[Room], "start a"),
            (&[PushThrough], "read b"),
            (&[PushThrough, Nothing], "read c"),
            (&[PushThrough, Room], "start b"),
            (&[Nothing, PushThrough, Room], "start c"),
            (&[Nothing, PushThrough, PushThrough], "start b"),
            (&[Nothing; 3], "held"),
        ] {
            assert_eq!(at(seen), expected);
        }
    }

    fn parse(usage: Value) -> Result<Reading, ReadError> {
        Reading::from_json(
            json!([{"usage": usage}]).to_string().as_bytes(),
            &mut Windows::default(),
        )
    }

    #[test]
    fn reads_either_window_or_both_and_rejects_partial_readings() {
        let short = json!({"windowMinutes": 300, "usedPercent": 24});
        let week = json!({"usedPercent": 31});
        for (usage, five, weekly) in [
            (
                json!({"primary": short, "secondary": week}),
                Some(24.),
                Some(31.),
            ),
            (json!({"primary": null, "secondary": week}), None, Some(31.)),
            (json!({"secondary": week}), None, Some(31.)),
            (
                json!({"primary": {"usedPercent": 100}, "secondary": week}),
                None,
                Some(31.),
            ),
            (
                json!({"primary": {"windowMinutes": 60}, "secondary": week}),
                None,
                Some(31.),
            ),
            (
                json!({"primary": short, "secondary": null}),
                Some(24.),
                None,
            ),
            (json!({"primary": short}), Some(24.), None),
        ] {
            let reading = parse(usage).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(reading.five_hour.map(|w| w.used), five);
            assert_eq!(reading.weekly.map(|w| w.used), weekly);
        }
        assert!(matches!(parse(json!({})), Err(ReadError::NoWindows)));
        assert!(matches!(
            parse(
                json!({"primary": {"windowMinutes": 300, "usedPercent": null}, "secondary": week})
            ),
            Err(ReadError::MissingPercentage(Window::FiveHour))
        ));
        assert!(matches!(
            parse(json!({"primary": short, "secondary": {"usedPercent": "31"}})),
            Err(ReadError::MissingPercentage(Window::Weekly))
        ));
    }

    #[test]
    fn decimal_ceilings_hold_at_equality_without_rounding_nearby_readings() {
        for (reserve, boundary, display) in [
            (66.6, 33.4_f64, "33.4"),
            (99.99, 0.01, "0.01"),
            (99.99999999999999, 0.00000000000001, "0"),
            (0.0001, 99.9999, "99.9999"),
            (12.907, 87.093, "87.093"),
            (0.0, 100.0, "100"),
        ] {
            let ceiling = Ceiling::from_reserve(reserve);
            assert_eq!(ceiling.to_string(), display);
            for (used, held) in [
                (boundary - 1e-6, false),
                (boundary - 5e-10, true),
                (boundary, true),
                (boundary.next_up(), true),
            ] {
                let reading = parse(json!({"secondary":{"usedPercent":used}}))
                    .unwrap_or_else(|error| panic!("{error}"));
                let reported = reading.weekly.unwrap().used;
                assert_eq!(reported, used);
                assert_eq!(ceiling.reached(reported), held, "{reserve} at {used}");
            }
        }
    }

    #[test]
    fn five_hour_ceiling_applies_before_weekly_push_through() {
        let account = Account::Claude("example");
        let until = ResetTime::parse("2040-04-01T12:00:00Z").unwrap();
        let now = until.instant - time::Duration::hours(1);
        for (used, five_hour, held) in [
            (99.9, 0., false),
            (100., 0., true),
            (101., 0., true),
            (89.9, 10., false),
            (90., 10., true),
            (0., 100., true),
            (-0.1, 100., true),
        ] {
            for weekly in [31, 95] {
                let reading = parse(json!({
                    "primary": {"windowMinutes": 300, "usedPercent": used},
                    "secondary": {"usedPercent": weekly}
                }))
                .unwrap_or_else(|e| panic!("{e}"));
                let reserve = Reserve {
                    five_hour,
                    weekly: None,
                };
                let mut gate = Gate::new("cm run", account, Ok(reading), reserve, None);
                let permission = gate.permission(account, Some(&until), now);
                if held {
                    assert!(matches!(permission, Permission::Hold));
                    let detail = &gate.ceiling_hold().unwrap().detail;
                    assert!(
                        detail.contains("5-hour, codexbar gave no resetsAt"),
                        "{detail}"
                    );
                } else if weekly == 95 {
                    assert!(matches!(permission, Permission::PushThrough(_)));
                } else {
                    assert!(matches!(permission, Permission::Start));
                }
            }
        }
    }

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
                    five_hour: None,
                    weekly: Some(Usage {
                        used: 99.0,
                        reset: Err(NoReset::Missing),
                    }),
                };
                let mut gate = Gate::new("cm run", account, Ok(reading), Reserve::default(), None);
                let permission = gate.permission(account, Some(&until), now);
                if now < boundary {
                    assert!(matches!(permission, Permission::PushThrough(_)), "{text}");
                } else {
                    assert!(matches!(permission, Permission::Hold), "{text}");
                    assert!(gate.hold().unwrap().detail.contains("entry lapsed"));
                }
            }
        }
    }

    #[test]
    fn an_override_stands_in_below_the_ceiling_and_before_until_only() {
        let unread = || Failure::Answer {
            why: ReadError::MissingPercentage(Window::Weekly),
            stderr: Vec::new(),
        };
        let tick = time::Duration::nanoseconds(1);
        for (account, ceiling) in [(Account::Codex, 95.0), (Account::Claude("example"), 90.0)] {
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
                let mut gate =
                    Gate::new("cm run", account, reading, Reserve::default(), Some(&owner));
                let permission = gate.permission(account, Some(&pushed), now);
                if starts {
                    assert!(matches!(permission, Permission::Override(_)), "{used}");
                } else {
                    assert!(matches!(permission, Permission::Hold), "{used} {ticks}");
                    let hold = &gate.hold().unwrap().detail;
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
