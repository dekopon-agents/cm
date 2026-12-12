//! Weekly allowances for one loop pass. A push-through binds to the reset the gauge read.

use std::cmp::Ordering;
use std::fmt;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

use super::wait::{self, Cause};

const CODEX_CEILING: f64 = 95.0;
const CLAUDE_CEILING: f64 = 90.0;
const DEADLINE: Duration = Duration::from_secs(30);
const RESET_TOLERANCE: time::Duration = time::Duration::hours(1);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Account<'a> {
    Codex,
    Claude(&'a str),
}

impl<'a> Account<'a> {
    pub(super) fn for_harness(
        harness: &str,
        profile: Option<&'a str>,
    ) -> Result<Self, AccountError> {
        match (harness, profile) {
            ("codex-exec", _) => Ok(Self::Codex),
            ("claude-print", None) => Err(AccountError::NoProfile),
            ("claude-print", Some(name))
                if name.is_empty() || name.eq_ignore_ascii_case("memory") || name.contains('/') =>
            {
                Err(AccountError::InvalidProfile(name.to_owned()))
            }
            ("claude-print", Some(name)) => Ok(Self::Claude(name)),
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

pub(super) enum AccountError {
    NoProfile,
    InvalidProfile(String),
    UnsupportedHarness(String),
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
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

    fn reached(&self, now: u64) -> bool {
        // unix_timestamp floors to a whole second, including before the Unix epoch.
        i128::from(now) >= i128::from(self.instant.unix_timestamp())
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
    NoReset(&'a NoReset),
    DifferentWeek {
        until: &'a ResetTime,
        reset: &'a ResetTime,
    },
    ResetPassed(&'a ResetTime),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Refusal {
    Lapsed,
    NoReset,
    DifferentWeek,
    ResetPassed,
}

impl Hold<'_> {
    fn reason(&self) -> Refusal {
        match self {
            Self::Lapsed(_) => Refusal::Lapsed,
            Self::NoReset(_) => Refusal::NoReset,
            Self::DifferentWeek { .. } => Refusal::DifferentWeek,
            Self::ResetPassed(_) => Refusal::ResetPassed,
        }
    }
}

impl fmt::Display for Hold<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lapsed(until) => write!(f, "the entry lapsed at {until}"),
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
    until: &'a ResetTime,
    reset: Result<&'a ResetTime, &'a NoReset>,
    now: u64,
) -> Result<(), Hold<'a>> {
    if until.reached(now) {
        return Err(Hold::Lapsed(until));
    }
    let reset = reset.map_err(Hold::NoReset)?;
    if until.too_far_from(reset) {
        return Err(Hold::DifferentWeek { until, reset });
    }
    if reset.reached(now) {
        return Err(Hold::ResetPassed(reset));
    }
    Ok(())
}

struct Reading {
    used: f64,
    reset: Result<ResetTime, NoReset>,
}

impl Reading {
    fn from_json(stdout: &[u8]) -> Result<Self, ReadError> {
        let value: Value = serde_json::from_slice(stdout).map_err(ReadError::Json)?;
        let weekly = value
            .as_array()
            .and_then(|providers| providers.first())
            .map(|provider| &provider["usage"]["secondary"])
            .ok_or(ReadError::MissingPercentage)?;
        let used = weekly["usedPercent"]
            .as_f64()
            .ok_or(ReadError::MissingPercentage)?;
        let reset = match &weekly["resetsAt"] {
            Value::Null => Err(NoReset::Missing),
            Value::String(text) => ResetTime::parse(text).map_err(NoReset::Invalid),
            _ => Err(NoReset::NotString),
        };
        Ok(Self { used, reset })
    }
}

enum ReadError {
    Spawn(io::Error),
    Io(io::Error),
    Exit(ExitStatus),
    Json(serde_json::Error),
    MissingPercentage,
    Deadline,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum ReadFailure {
    Spawn,
    Io,
    Exit,
    Json,
    MissingPercentage,
    Deadline,
}

impl ReadError {
    fn reason(&self) -> ReadFailure {
        match self {
            Self::Spawn(_) => ReadFailure::Spawn,
            Self::Io(_) => ReadFailure::Io,
            Self::Exit(_) => ReadFailure::Exit,
            Self::Json(_) => ReadFailure::Json,
            Self::MissingPercentage => ReadFailure::MissingPercentage,
            Self::Deadline => ReadFailure::Deadline,
        }
    }
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(error) => write!(f, "could not run codexbar: {error}"),
            Self::Io(error) => write!(f, "could not read codexbar: {error}"),
            Self::Exit(status) => write!(f, "codexbar exited with {status}"),
            Self::Json(error) => write!(f, "invalid codexbar JSON: {error}"),
            Self::MissingPercentage => f.write_str("no number at usage.secondary.usedPercent"),
            Self::Deadline => write!(
                f,
                "codexbar passed its {}-second deadline",
                DEADLINE.as_secs()
            ),
        }
    }
}

struct Failure {
    why: ReadError,
    stderr: Vec<u8>,
    cleanup: Vec<io::Error>,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (stderr {:?})",
            self.why,
            String::from_utf8_lossy(&self.stderr).trim()
        )?;
        for error in &self.cleanup {
            write!(f, ". Could not clean up codexbar ({error})")?;
        }
        Ok(())
    }
}

async fn read(profile_dir: Option<&Path>) -> Result<Reading, Failure> {
    let mut command = Command::new("codexbar");
    command
        .arg("usage")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .env_remove("CLAUDE_CONFIG_DIR")
        .kill_on_drop(true);
    match profile_dir {
        None => {
            command.args(["--provider", "codex", "--json"]);
        }
        Some(dir) => {
            command
                .args(["--provider", "claude", "--source", "cli", "--json"])
                .env("CLAUDE_CONFIG_DIR", dir);
        }
    }
    let end = tokio::time::Instant::now() + DEADLINE;
    let mut child = command.spawn().map_err(|error| Failure {
        why: ReadError::Spawn(error),
        stderr: Vec::new(),
        cleanup: Vec::new(),
    })?;
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let output = async {
        if let (Some(mut out), Some(mut err)) = (child.stdout.take(), child.stderr.take()) {
            tokio::try_join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr))?;
        }
        // Keep the leader's PID reserved until both pipes close. At the deadline the
        // leader may have exited while another member of the group still holds a pipe.
        child.wait().await
    };
    let result = tokio::select! {
        biased;
        () = tokio::time::sleep_until(end) => Err(ReadError::Deadline),
        status = output => status.map_err(ReadError::Io),
    };
    let (reading, cleanup) = match result {
        Ok(status) if status.success() => (Reading::from_json(&stdout), Vec::new()),
        Ok(status) => (Err(ReadError::Exit(status)), Vec::new()),
        Err(error) => (Err(error), stop_group(&mut child).await),
    };
    reading.map_err(|why| Failure {
        why,
        stderr,
        cleanup,
    })
}

async fn stop_group(child: &mut Child) -> Vec<io::Error> {
    let group = child.id().and_then(|id| Pid::from_raw(id as i32));
    let killed = group.map_or_else(
        || Err(io::Error::other("codexbar has no process group ID")),
        |group| match kill_process_group(group, Signal::KILL) {
            Ok(()) | Err(rustix::io::Errno::SRCH) => Ok(()),
            Err(error) => Err(error.into()),
        },
    );
    let mut errors = Vec::new();
    if let Err(error) = killed {
        errors.push(error);
        if let Err(error) = child.start_kill() {
            errors.push(error);
        }
    }
    if let Err(error) = child.wait().await {
        errors.push(error);
    }
    errors
}

pub(super) struct Gate(State);

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Weekly {
    Ceiling {
        reset: Option<OffsetDateTime>,
        refusal: Option<Refusal>,
    },
    Unread {
        failure: ReadFailure,
        refusal: Option<Refusal>,
    },
}

impl Weekly {
    pub(super) fn continues(&self, previous: &Self) -> bool {
        match (self, previous) {
            (
                Self::Ceiling {
                    reset: Some(reset),
                    refusal,
                },
                Self::Ceiling {
                    reset: Some(previous),
                    refusal: previous_refusal,
                },
            ) => refusal == previous_refusal && (*reset - *previous).abs() <= RESET_TOLERANCE,
            _ => self == previous,
        }
    }
}

pub(super) enum Permission<'a> {
    Start,
    PushThrough(&'a ResetTime),
    Hold,
}

enum State {
    BelowCeiling,
    AtCeiling {
        reading: Result<Reading, Failure>,
        announced: bool,
    },
    Held(wait::Hold),
}

impl Gate {
    pub(super) async fn read(account: Account<'_>, profile_dir: Option<&Path>) -> Self {
        let reading = read(profile_dir).await;
        Self(
            if reading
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
        )
    }

    pub(super) fn hold(&self) -> Option<&wait::Hold> {
        match &self.0 {
            State::Held(hold) => Some(hold),
            _ => None,
        }
    }

    pub(super) fn permission<'a>(
        &mut self,
        account: Account<'_>,
        until: Option<&'a ResetTime>,
        now: u64,
    ) -> Permission<'a> {
        let reading = match &self.0 {
            State::BelowCeiling => return Permission::Start,
            State::AtCeiling { reading, .. } => reading,
            State::Held(_) => return Permission::Hold,
        };
        let reset = match reading {
            Ok(value) => value.reset.as_ref(),
            Err(_) => Err(&NoReset::GaugeUnread),
        };
        let (refusal, refusal_detail) = match until {
            Some(until) => match check(until, reset, now) {
                Ok(()) => return Permission::PushThrough(until),
                Err(reason) => (
                    Some(reason.reason()),
                    format!(". push_through until {until} refused ({reason})"),
                ),
            },
            None => (None, String::new()),
        };
        let usage = match reading {
            Ok(value) => match &value.reset {
                Ok(reset) => format!("{}% weekly, reset {reset}", value.used),
                Err(why) => format!("{}% weekly, {why}", value.used),
            },
            Err(error) => format!("weekly gauge unread: {error}"),
        };
        let ceiling = account.ceiling();
        self.0 = State::Held(wait::Hold {
            cause: Cause::Weekly {
                account: account.to_string(),
                reason: match reading {
                    Ok(reading) => Weekly::Ceiling {
                        reset: match &reading.reset {
                            Ok(reset) => Some(reset.instant),
                            Err(_) => None, // The reset error is included in the detail above.
                        },
                        refusal,
                    },
                    Err(error) => Weekly::Unread {
                        failure: error.why.reason(),
                        refusal,
                    },
                },
            },
            detail: format!("{usage}, ceiling {ceiling}%{refusal_detail}"),
            release: None,
        });
        Permission::Hold
    }

    pub(super) fn announce(&mut self, account: Account<'_>, until: &ResetTime) {
        if let State::AtCeiling { announced, .. } = &mut self.0
            && !std::mem::replace(announced, true)
        {
            eprintln!("cm run: {account} pushed through (push_through until {until})");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        AGE,
        wait::{Wait, Waiting, Waits},
    };
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::time::Instant;

    #[test]
    fn diagnostic_changes_do_not_postpone_the_owner_notice() {
        for valid_read in [false, true] {
            let mut waits = Waits::default();
            let mut messages = Vec::new();
            let began = Instant::now();
            let until = ResetTime::parse("2026-12-15T00:00:00Z").unwrap();
            for (elapsed, diagnostic) in [(0, "00"), (AGE, "01"), (AGE + 1, "02"), (2 * AGE, "03")]
            {
                let reading = if valid_read {
                    Ok(Reading {
                        used: 96.0,
                        reset: ResetTime::parse(&format!("2026-12-14T00:00:{diagnostic}Z"))
                            .map_err(NoReset::Invalid),
                    })
                } else {
                    Err(Failure {
                        why: ReadError::Exit(ExitStatus::from_raw(1 << 8)),
                        stderr: format!("{diagnostic}: weekly service unavailable").into_bytes(),
                        cleanup: Vec::new(),
                    })
                };
                let mut gate = Gate(State::AtCeiling {
                    reading,
                    announced: false,
                });
                assert!(matches!(
                    gate.permission(Account::Codex, Some(&until), elapsed),
                    Permission::Hold
                ));
                let hold = gate.hold().unwrap();
                let stalls = waits.observe(
                    [("full", "first"), ("ready", "second"), ("ready", "third")].map(
                        |(lane, card)| Waiting {
                            lane,
                            card,
                            wait: Wait::Held(hold),
                        },
                    ),
                    None,
                    began + Duration::from_secs(elapsed),
                    elapsed,
                    |line| messages.push(line),
                );
                assert!(stalls.is_empty());
                assert_eq!(messages.len(), if elapsed <= AGE { 1 } else { 2 });
            }
            assert!(messages[0].contains("codex held"));
            assert!(messages[1].contains("owner notice: codex held"));
            assert!(messages[1].contains("Cards first, second, third"));
            assert!(messages[1].contains(if valid_read {
                "T00:00:02Z"
            } else {
                "02: weekly"
            }));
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
            let boundary = earlier.instant.unix_timestamp() as u64;
            assert!(check(&until, Ok(&reset), boundary - 1).is_ok());
            for now in [boundary, boundary + 1] {
                let line = match check(&until, Ok(&reset), now) {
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
        let now = reset.instant.unix_timestamp() as u64;
        let lapsed = ResetTime::parse("2026-12-14T12:00:00.900Z").unwrap();
        let wrong_week = ResetTime::parse("2026-12-14T13:00:00.501Z").unwrap();
        let within_an_hour = ResetTime::parse("2026-12-14T14:00:00.500+01:00").unwrap();
        assert!(matches!(
            check(&lapsed, Err(&NoReset::Missing), now),
            Err(Hold::Lapsed(_))
        ));
        assert!(matches!(
            check(&wrong_week, Err(&NoReset::Missing), now),
            Err(Hold::NoReset(_))
        ));
        assert!(matches!(
            check(&wrong_week, Ok(&reset), now),
            Err(Hold::DifferentWeek { .. })
        ));
        assert!(check(&within_an_hour, Ok(&reset), now - 1).is_ok());
        assert!(matches!(
            check(&within_an_hour, Ok(&reset), now),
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
