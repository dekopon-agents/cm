//! Weekly allowances from this pass's reading and the clock.

use std::fmt;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;
use time::{Month, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

const CODEX_CEILING: f64 = 95.0;
const CLAUDE_CEILING: f64 = 90.0;
const DEADLINE: Duration = Duration::from_secs(30);
const WEEK: time::Duration = time::Duration::weeks(1);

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
pub(super) struct Timestamp {
    text: String,
    instant: OffsetDateTime,
}

impl Timestamp {
    pub(super) fn parse(text: &str) -> Result<Self, TimeError> {
        if text.len() == 10 {
            let instant = OffsetDateTime::parse(&format!("{text}T00:00:00Z"), &Rfc3339)
                .map_err(TimeError::Parse)?;
            return Ok(Self {
                text: text.to_owned(),
                instant,
            });
        }
        Self::parse_rfc3339(text)
    }

    fn parse_rfc3339(text: &str) -> Result<Self, TimeError> {
        // The time crate also accepts a date/time separator outside the RFC 3339 grammar.
        if !matches!(text.as_bytes().get(10), Some(b'T' | b't')) {
            return Err(TimeError::Separator);
        }
        let instant = OffsetDateTime::parse(text, &Rfc3339).map_err(TimeError::Parse)?;
        // The time crate validates the UTC month-end position of :60.
        if matches!(text.as_bytes().get(17..19), Some(b"60"))
            && !instant
                .checked_to_offset(UtcOffset::UTC)
                .is_some_and(recorded_leap_second)
        {
            return Err(TimeError::UnknownLeapSecond);
        }
        Ok(Self {
            text: text.to_owned(),
            instant,
        })
    }

    fn second(&self) -> i64 {
        self.instant.unix_timestamp()
    }

    fn shifted(&self, by: time::Duration) -> ShiftedTime<'_> {
        ShiftedTime {
            second: self.second() + by.whole_seconds(),
            fraction: self.fraction(),
        }
    }

    fn more_than_a_week_after(&self, from: &Self) -> bool {
        let elapsed = self.instant - from.instant;
        // RFC 3339 permits more fractional digits than OffsetDateTime stores.
        elapsed > WEEK || (elapsed == WEEK && self.fraction() > from.fraction())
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

fn recorded_leap_second(utc: OffsetDateTime) -> bool {
    // UTC insertion dates from the IERS leap-second table (Bulletin C 72).
    // https://hpiers.obspm.fr/iers/bul/bulc/Leap_Second.dat
    const JUNE: &[i32] = &[
        1972, 1981, 1982, 1983, 1985, 1992, 1993, 1994, 1997, 2012, 2015,
    ];
    const DECEMBER: &[i32] = &[
        1972, 1973, 1974, 1975, 1976, 1977, 1978, 1979, 1987, 1989, 1990, 1995, 1998, 2005, 2008,
        2016,
    ];
    match (utc.month(), utc.day()) {
        (Month::June, 30) => JUNE.contains(&utc.year()),
        (Month::December, 31) => DECEMBER.contains(&utc.year()),
        _ => false,
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

#[derive(Debug)]
pub(super) enum TimeError {
    Separator,
    UnknownLeapSecond,
    Parse(time::error::Parse),
}

impl fmt::Display for TimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Separator => f.write_str("expected T between the date and time"),
            Self::UnknownLeapSecond => f.write_str("no leap second at this UTC time"),
            Self::Parse(error) => error.fmt(f),
        }
    }
}

#[derive(Debug)]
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

fn reached(second: i64, now: u64) -> bool {
    // unix_timestamp floors to a whole second, including before the Unix epoch.
    i128::from(now) >= i128::from(second)
}

#[derive(Debug)]
struct ShiftedTime<'a> {
    second: i64,
    fraction: &'a str,
}

impl fmt::Display for ShiftedTime<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let t = match OffsetDateTime::from_unix_timestamp(self.second) {
            Ok(t) => t,
            Err(error) => {
                return write!(f, "{} seconds since the Unix epoch ({error})", self.second);
            }
        };
        write!(
            f,
            "{}T{:02}:{:02}:{:02}",
            t.date(),
            t.hour(),
            t.minute(),
            t.second()
        )?;
        if !self.fraction.is_empty() {
            write!(f, ".{}", self.fraction)?;
        }
        f.write_str("Z")
    }
}

pub(super) struct PushThrough {
    pub(super) from: Timestamp,
    pub(super) until: Option<Timestamp>,
}

#[derive(Debug)]
enum End<'a> {
    Configured(&'a Timestamp),
    WeekAfterFrom(ShiftedTime<'a>),
    Reset(&'a Timestamp),
}

impl End<'_> {
    fn second(&self) -> i64 {
        match self {
            Self::Configured(time) | Self::Reset(time) => time.second(),
            Self::WeekAfterFrom(time) => time.second,
        }
    }
}

impl fmt::Display for End<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configured(time) => write!(f, "at the configured end {time}"),
            Self::WeekAfterFrom(time) => write!(f, "at {time}, seven days after from"),
            Self::Reset(time) => write!(f, "at the weekly reset {time}"),
        }
    }
}

#[derive(Debug)]
enum Hold<'a> {
    NotBegun(&'a Timestamp),
    Ended(End<'a>),
    DifferentWeek(ShiftedTime<'a>),
    NoReset(&'a NoReset),
}

impl fmt::Display for Hold<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotBegun(from) => write!(f, "push_through has not begun (from {from})"),
            Self::Ended(end) => write!(f, "push_through ended {end}"),
            Self::DifferentWeek(began) => write!(
                f,
                "push_through ended: the week turned over since from (the week began at {began})"
            ),
            Self::NoReset(why) => write!(f, "push_through could not be tied to a week ({why})"),
        }
    }
}

fn check<'a>(
    account: Account<'_>,
    entry: &'a PushThrough,
    reset: Result<&'a Timestamp, &'a NoReset>,
    now: u64,
) -> Result<End<'a>, Hold<'a>> {
    if !reached(entry.from.second(), now) {
        return Err(Hold::NotBegun(&entry.from));
    }
    let own_end = entry.until.as_ref().map_or(
        End::WeekAfterFrom(entry.from.shifted(WEEK)),
        End::Configured,
    );
    let own_end_reached = reached(own_end.second(), now);
    let end = match reset {
        Ok(reset) if reset.more_than_a_week_after(&entry.from) => {
            if !own_end_reached {
                return Err(Hold::DifferentWeek(reset.shifted(-WEEK)));
            }
            own_end
        }
        Ok(reset) if reset.second() <= own_end.second() => End::Reset(reset),
        Err(why) if matches!(account, Account::Codex) && !own_end_reached => {
            return Err(Hold::NoReset(why));
        }
        _ => own_end,
    };
    if reached(end.second(), now) {
        Err(Hold::Ended(end))
    } else {
        Ok(end)
    }
}

struct Reading {
    used: f64,
    reset: Result<Timestamp, NoReset>,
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
            Value::String(text) => Timestamp::parse_rfc3339(text).map_err(NoReset::Invalid),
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

pub(super) enum StartPhase<'a> {
    BeforeSetup,
    BeforeSend(&'a mut Option<String>),
}

enum State {
    BelowCeiling,
    Limited {
        reading: Result<Reading, Failure>,
        announced: bool,
        waiting_reported: bool,
        hold_reported: bool,
    },
}

impl Gate {
    pub(super) async fn read(account: Account<'_>, profile_dir: Option<&Path>) -> Self {
        let reading = read(profile_dir).await;
        if let Ok(reading) = &reading
            && let Err(reason @ (NoReset::Invalid(_) | NoReset::NotString)) = &reading.reset
        {
            eprintln!("cm run: {account}: {reason}");
        }
        Self(
            if reading
                .as_ref()
                .is_ok_and(|reading| reading.used < account.ceiling())
            {
                State::BelowCeiling
            } else {
                State::Limited {
                    reading,
                    announced: false,
                    waiting_reported: false,
                    hold_reported: false,
                }
            },
        )
    }

    pub(super) fn can_start<'a>(
        &mut self,
        account: Account<'_>,
        entry: Option<&PushThrough>,
        now: u64,
        lanes: impl Iterator<Item = &'a str>,
        phase: StartPhase<'_>,
    ) -> bool {
        let State::Limited {
            reading,
            announced,
            waiting_reported,
            hold_reported,
        } = &mut self.0
        else {
            return true;
        };
        let reading = reading.as_ref();
        let reset = match reading {
            Ok(value) => value.reset.as_ref(),
            Err(_) => Err(&NoReset::GaugeUnread),
        };
        let hold = match entry.map(|entry| check(account, entry, reset, now)) {
            Some(Ok(end)) => {
                if let StartPhase::BeforeSend(message) = phase
                    && !std::mem::replace(announced, true)
                {
                    let unread = match reading {
                        Ok(_) => String::new(),
                        Err(error) => format!(" (weekly gauge unread: {error})"),
                    };
                    *message = Some(format!(
                        "cm run: {account} pushed through (push_through ends {end}){unread}"
                    ));
                }
                return true;
            }
            Some(Err(hold)) => Some(hold),
            None => None,
        };

        // Only the messages are deduplicated. A later opportunity may reach from
        // after an earlier one was held, or reach an end after a start was sent.
        let reported = if matches!(hold, Some(Hold::NotBegun(_))) {
            waiting_reported
        } else {
            hold_reported
        };
        if !std::mem::replace(reported, true) {
            let usage = match reading {
                Ok(value) => match &value.reset {
                    Ok(reset) => format!("{}% weekly, reset {reset}", value.used),
                    Err(_) => format!("{}% weekly", value.used),
                },
                Err(error) => format!("weekly gauge unread: {error}"),
            };
            let lanes = lanes.collect::<Vec<_>>().join(", ");
            let ceiling = account.ceiling();
            let reason = hold.map_or_else(String::new, |hold| format!(". {hold}"));
            eprintln!(
                "cm run: {account} held ({usage}, ceiling {ceiling}%), lanes {lanes}{reason}"
            );
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nonexistent_leap_second_in_resets_at_cannot_authorize_codex() {
        let entry = PushThrough {
            from: Timestamp::parse("2026-11-29").unwrap(),
            until: None,
        };
        let now = Timestamp::parse("2026-11-30").unwrap().second() as u64;
        for text in ["2026-11-30T23:59:60Z", "2026-11-30T18:59:60-05:00"] {
            let stdout = format!(
                r#"[{{"usage":{{"secondary":{{"usedPercent":99,"resetsAt":"{text}"}}}}}}]"#
            );
            let reading =
                Reading::from_json(stdout.as_bytes()).unwrap_or_else(|error| panic!("{error}"));
            let decision = check(Account::Codex, &entry, reading.reset.as_ref(), now);
            assert!(
                matches!(decision, Err(Hold::NoReset(NoReset::Invalid(_)))),
                "{text}: {decision:?}"
            );
        }
    }

    #[test]
    fn rfc3339_accepts_recorded_leap_seconds_in_utc_or_with_an_offset() {
        for text in [
            "1972-06-30T23:59:60Z",
            "1990-12-31T15:59:60-08:00",
            "2017-01-01T00:59:60.5+01:00",
            "2026-11-30T23:59:59.999999999Z",
        ] {
            assert!(Timestamp::parse_rfc3339(text).is_ok(), "{text}");
        }
    }

    #[test]
    fn from_until_and_reset_boundaries_apply_at_the_whole_second() {
        let entry = PushThrough {
            from: Timestamp::parse("2026-12-12").unwrap(),
            until: Some(Timestamp::parse("2026-12-14T07:00:00.500-05:00").unwrap()),
        };
        let reset = Timestamp::parse_rfc3339("2026-12-13T18:00:00.500Z").unwrap();
        let codex = Account::Codex;
        let from = entry.from.second() as u64;
        assert!(matches!(
            check(codex, &entry, Ok(&reset), from - 1),
            Err(Hold::NotBegun(_))
        ));
        for now in [from, from + 1] {
            assert!(matches!(
                check(codex, &entry, Ok(&reset), now),
                Ok(End::Reset(_))
            ));
        }

        let boundary = reset.second() as u64;
        assert!(check(codex, &entry, Ok(&reset), boundary - 1).is_ok());
        for now in [boundary, boundary + 1] {
            assert!(matches!(
                check(codex, &entry, Ok(&reset), now),
                Err(Hold::Ended(End::Reset(_)))
            ));
        }

        let claude = Account::Claude("review");
        let until = entry.until.as_ref().unwrap().second() as u64;
        assert!(matches!(
            check(claude, &entry, Err(&NoReset::Missing), until - 1),
            Ok(End::Configured(_))
        ));
        for now in [until, until + 1] {
            assert!(matches!(
                check(claude, &entry, Err(&NoReset::Missing), now),
                Err(Hold::Ended(End::Configured(_)))
            ));
        }
    }

    #[test]
    fn a_reset_more_than_seven_days_after_from_means_the_week_turned_over() {
        let entry = PushThrough {
            from: Timestamp::parse("2026-12-12T00:00:00.1234567891Z").unwrap(),
            until: Some(Timestamp::parse("2026-12-21").unwrap()),
        };
        let reset = Timestamp::parse_rfc3339("2026-12-19T01:00:00.123456789100+01:00").unwrap();
        let boundary = reset.second() as u64;
        assert!(matches!(
            check(Account::Codex, &entry, Ok(&reset), boundary - 1),
            Ok(End::Reset(_))
        ));
        assert!(matches!(
            check(Account::Codex, &entry, Ok(&reset), boundary),
            Err(Hold::Ended(End::Reset(_)))
        ));
        for (text, week_began) in [
            (
                "2026-12-19T00:00:01.1234567891Z",
                "2026-12-12T00:00:01.1234567891Z",
            ),
            (
                "2026-12-19T00:00:00.1234567892Z",
                "2026-12-12T00:00:00.1234567892Z",
            ),
        ] {
            let reset = Timestamp::parse_rfc3339(text).unwrap();
            let hold = check(Account::Codex, &entry, Ok(&reset), boundary - 1).unwrap_err();
            assert!(matches!(hold, Hold::DifferentWeek(_)));
            assert!(hold.to_string().contains(week_began), "{hold}");
        }
    }
}
