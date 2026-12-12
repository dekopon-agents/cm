//! Weekly gauges and start permissions for the runner.

use std::fmt;
use std::io;
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::process::{Pid, Signal, kill_process_group};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};

const CODEX_CEILING: f64 = 95.0;
const CLAUDE_CEILING: f64 = 90.0;
const DEADLINE: Duration = Duration::from_secs(30);
const SECOND: i128 = 1_000_000_000;
const WEEK: i128 = 7 * 24 * 60 * 60 * SECOND;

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
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub(super) struct ResetTime {
    text: String,
    instant: OffsetDateTime,
}

impl TryFrom<String> for ResetTime {
    type Error = TimeError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        Self::parse(&text)
    }
}

impl From<ResetTime> for String {
    fn from(time: ResetTime) -> Self {
        time.text
    }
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

    fn unix_nanos(&self) -> i128 {
        self.instant.unix_timestamp_nanos()
    }

    fn has_subnanosecond_fraction(&self) -> bool {
        self.text
            .as_bytes()
            .get(19..)
            .and_then(|tail| tail.strip_prefix(b"."))
            .into_iter()
            .flatten()
            .take_while(|digit| digit.is_ascii_digit())
            .skip(9)
            .any(|digit| *digit != b'0')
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

#[derive(Deserialize, Serialize)]
pub(super) struct PushThrough {
    until: Option<ResetTime>,
    written_at: EditTime,
    reset: Option<ResetBoundary>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(untagged)]
pub(super) enum EditTime {
    Precise { seconds: i64, nanos: u32 },
    // Older state files recorded the settings file time in whole seconds.
    Seconds(i64),
}

impl EditTime {
    fn unix_nanos(self) -> i128 {
        match self {
            Self::Precise { seconds, nanos } => join_timestamp(seconds, nanos),
            Self::Seconds(seconds) => join_timestamp(seconds, 0),
        }
    }
}

impl TryFrom<SystemTime> for EditTime {
    type Error = std::num::TryFromIntError;

    fn try_from(written: SystemTime) -> Result<Self, Self::Error> {
        let nanos = |duration: Duration| {
            i128::from(duration.as_secs()) * SECOND + i128::from(duration.subsec_nanos())
        };
        let unix_nanos = match written.duration_since(UNIX_EPOCH) {
            Ok(duration) => nanos(duration),
            Err(before) => -nanos(before.duration()),
        };
        let (seconds, nanos) = split_timestamp(unix_nanos);
        Ok(Self::Precise {
            seconds: seconds.try_into()?,
            nanos,
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum ResetBoundary {
    Inferred { seconds: i64, nanos: u32 },
    Reported(ResetTime),
}

impl ResetBoundary {
    fn unix_nanos(&self) -> i128 {
        match self {
            Self::Inferred { seconds, nanos } => join_timestamp(*seconds, *nanos),
            Self::Reported(reset) => reset.unix_nanos(),
        }
    }
}

fn join_timestamp(seconds: i64, nanos: u32) -> i128 {
    i128::from(seconds) * SECOND + i128::from(nanos)
}

fn split_timestamp(unix_nanos: i128) -> (i128, u32) {
    (
        unix_nanos.div_euclid(SECOND),
        unix_nanos.rem_euclid(SECOND) as u32,
    )
}

impl PushThrough {
    pub(super) fn new(until: Option<ResetTime>, written_at: EditTime) -> Self {
        Self {
            until,
            written_at,
            reset: None,
        }
    }

    pub(super) fn update(&mut self, until: Option<ResetTime>, written_at: EditTime) -> bool {
        if self.until == until {
            return false;
        }
        *self = Self::new(until, written_at);
        true
    }

    pub(super) fn observe(&mut self, reset: &ResetTime) -> bool {
        let reported = reset.unix_nanos();
        // Count a boundary only if it is strictly after the edit. RFC 3339 can carry
        // more fractional digits than the filesystem or OffsetDateTime.
        let elapsed = reported
            - self.written_at.unix_nanos()
            - i128::from(!reset.has_subnanosecond_fraction());
        if elapsed < 0 {
            return false;
        }
        // Count back to the first boundary strictly after the edit, then keep the
        // earliest effective boundary. A different reading must not extend an entry.
        let weeks = elapsed / WEEK;
        let boundary = reported - weeks * WEEK;
        if self
            .reset
            .as_ref()
            .is_some_and(|prior| prior.unix_nanos() <= boundary)
        {
            return false;
        }
        self.reset = Some(if weeks == 0 {
            ResetBoundary::Reported(reset.clone())
        } else {
            let (seconds, nanos) = split_timestamp(boundary);
            // The boundary falls between the stored edit and the RFC 3339 report.
            ResetBoundary::Inferred {
                seconds: seconds as i64,
                nanos,
            }
        });
        true
    }

    pub(super) fn normalize_reset(&mut self) {
        // Older state files saved a raw report even when the effective reset was inferred.
        match self.reset.take() {
            Some(ResetBoundary::Reported(reset)) => {
                self.observe(&reset);
            }
            boundary => self.reset = boundary,
        }
    }

    fn end(&self) -> End<'_> {
        let written_end = match &self.until {
            Some(until) => End::Until(until),
            None => End::Week(self.written_at.unix_nanos() + WEEK),
        };
        match &self.reset {
            Some(ResetBoundary::Reported(reset))
                if reset.unix_nanos() < written_end.unix_nanos() =>
            {
                End::Reset(reset)
            }
            Some(boundary @ ResetBoundary::Inferred { .. })
                if boundary.unix_nanos() < written_end.unix_nanos() =>
            {
                End::PreviousReset(boundary.unix_nanos())
            }
            _ => written_end,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum End<'a> {
    Until(&'a ResetTime),
    Week(i128),
    Reset(&'a ResetTime),
    PreviousReset(i128),
}

impl End<'_> {
    fn unix_nanos(self) -> i128 {
        match self {
            Self::Until(time) | Self::Reset(time) => time.unix_nanos(),
            Self::Week(nanos) | Self::PreviousReset(nanos) => nanos,
        }
    }

    fn second(self) -> i128 {
        // Starts are authorized at whole-second resolution.
        self.unix_nanos().div_euclid(SECOND)
    }
}

impl fmt::Display for End<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Until(until) => write!(f, "at the configured end {until}"),
            Self::Week(_) => f.write_str("one week after the settings edit"),
            Self::Reset(reset) => write!(f, "at the weekly reset {reset}"),
            Self::PreviousReset(_) => f.write_str("at a previous weekly reset"),
        }
    }
}

enum Reset {
    Reported(ResetTime),
    Missing,
    Invalid(TimeError),
    NotString,
}

struct Reading {
    used: Result<f64, Failure>,
    reset: Reset,
}

impl Reading {
    fn from_output(
        stdout: &[u8],
        stderr: Vec<u8>,
        cleanup: Vec<io::Error>,
        command: Result<(), ReadError>,
    ) -> Self {
        let (value, command, output_error) = match serde_json::from_slice::<Value>(stdout) {
            Ok(value) => (value, command, None),
            Err(error) => match command {
                Ok(()) => (Value::Null, Err(ReadError::Json(error)), None),
                Err(why) => (Value::Null, Err(why), (!stdout.is_empty()).then_some(error)),
            },
        };
        let weekly = value
            .as_array()
            .and_then(|providers| providers.first())
            .map_or(&Value::Null, |provider| &provider["usage"]["secondary"]);
        let used = command
            .and_then(|()| {
                weekly["usedPercent"]
                    .as_f64()
                    .ok_or(ReadError::MissingPercentage)
            })
            .map_err(|why| Failure {
                why,
                stderr,
                cleanup,
                output_error,
            });
        let reset = match &weekly["resetsAt"] {
            Value::Null => Reset::Missing,
            Value::String(text) => match ResetTime::parse(text) {
                Ok(reset) => Reset::Reported(reset),
                Err(error) => Reset::Invalid(error),
            },
            _ => Reset::NotString,
        };
        Self { used, reset }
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
    output_error: Option<serde_json::Error>,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} (stderr {:?})",
            self.why,
            String::from_utf8_lossy(&self.stderr).trim()
        )?;
        if let Some(error) = &self.output_error {
            write!(f, ". Invalid codexbar JSON ({error})")?;
        }
        for error in &self.cleanup {
            write!(f, ". Could not clean up codexbar ({error})")?;
        }
        Ok(())
    }
}

async fn read(profile_dir: Option<&Path>) -> Reading {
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
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Reading::from_output(&[], Vec::new(), Vec::new(), Err(ReadError::Spawn(error)));
        }
    };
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
    let (command, cleanup) = match result {
        Ok(status) if status.success() => (Ok(()), Vec::new()),
        Ok(status) => (Err(ReadError::Exit(status)), Vec::new()),
        Err(error) => (Err(error), stop_group(&mut child).await),
    };
    // Complete output can contain a usable reset even when the command failed.
    Reading::from_output(&stdout, stderr, cleanup, command)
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

pub(super) enum Permission<'a> {
    Start,
    PushThrough(End<'a>),
    Hold,
}

enum State {
    Checked {
        reading: Reading,
        announced: bool,
        expiry_reported: bool,
    },
    Held,
}

impl Gate {
    pub(super) async fn read(account: Account<'_>, profile_dir: Option<&Path>) -> Self {
        let reading = read(profile_dir).await;
        match &reading.reset {
            Reset::Invalid(error) => eprintln!("cm run: {account}: invalid resetsAt: {error}"),
            Reset::NotString => eprintln!("cm run: {account}: resetsAt is not a time string"),
            Reset::Missing | Reset::Reported(_) => {}
        }
        Self(State::Checked {
            reading,
            announced: false,
            expiry_reported: false,
        })
    }

    pub(super) fn reset(&self) -> Option<&ResetTime> {
        match &self.0 {
            State::Checked {
                reading:
                    Reading {
                        reset: Reset::Reported(reset),
                        ..
                    },
                ..
            } => Some(reset),
            _ => None,
        }
    }

    pub(super) fn held(&self) -> bool {
        matches!(self.0, State::Held)
    }

    pub(super) fn permission<'a>(
        &mut self,
        account: Account<'_>,
        entry: Option<&'a PushThrough>,
        now: u64,
        lanes: impl Iterator<Item = &'a str>,
    ) -> Permission<'a> {
        let State::Checked {
            reading,
            expiry_reported,
            ..
        } = &mut self.0
        else {
            return Permission::Hold;
        };
        let end = entry.map(PushThrough::end);
        let ceiling = account.ceiling();
        if reading.used.as_ref().is_ok_and(|used| *used < ceiling) {
            if let Some(end) = end
                && i128::from(now) >= end.second()
                && !std::mem::replace(expiry_reported, true)
            {
                eprintln!("cm run: {account}: push_through ended {end}");
            }
            return Permission::Start;
        }
        if let Some(end) = end
            && i128::from(now) < end.second()
        {
            return Permission::PushThrough(end);
        }
        let expiry = end.map_or_else(String::new, |end| format!(". push_through ended {end}"));
        let usage = match &reading.used {
            Ok(used) => match &reading.reset {
                Reset::Reported(reset) => format!("{used}% weekly, reset {reset}"),
                _ => format!("{used}% weekly"),
            },
            Err(error) => format!("weekly gauge unread: {error}"),
        };
        let lanes = lanes.collect::<Vec<_>>().join(", ");
        eprintln!("cm run: {account} held ({usage}, ceiling {ceiling}%), lanes {lanes}{expiry}");
        self.0 = State::Held;
        Permission::Hold
    }

    pub(super) fn announce(&mut self, account: Account<'_>, end: End<'_>) {
        if let State::Checked {
            announced, reading, ..
        } = &mut self.0
            && !std::mem::replace(announced, true)
        {
            let unread = match &reading.used {
                Ok(_) => String::new(),
                Err(error) => format!(" (weekly gauge unread: {error})"),
            };
            eprintln!("cm run: {account} pushed through (push_through ends {end}){unread}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_boundary_holds_at_the_whole_second() {
        for (until, reset, expected) in [
            (
                "2026-12-14T07:00:00.500-05:00",
                "2026-12-15T12:00:00Z",
                "configured end",
            ),
            (
                "2026-12-15T12:00:00Z",
                "2026-12-14T12:00:00.500Z",
                "weekly reset",
            ),
        ] {
            let until = ResetTime::parse(until).unwrap();
            let reset = ResetTime::parse(reset).unwrap();
            let boundary = u64::try_from(
                until
                    .instant
                    .unix_timestamp()
                    .min(reset.instant.unix_timestamp()),
            )
            .unwrap();
            let mut entry =
                PushThrough::new(Some(until), EditTime::Seconds(boundary as i64 - 86_400));
            entry.observe(&reset);
            let mut gate = Gate(State::Checked {
                reading: Reading {
                    used: Ok(99.0),
                    reset: Reset::Reported(reset),
                },
                announced: false,
                expiry_reported: false,
            });
            let permission = gate.permission(
                Account::Codex,
                Some(&entry),
                boundary - 1,
                ["build"].into_iter(),
            );
            let Permission::PushThrough(end) = permission else {
                panic!("start held before the boundary");
            };
            assert!(end.to_string().contains(expected));
            assert!(matches!(
                gate.permission(
                    Account::Codex,
                    Some(&entry),
                    boundary,
                    ["build"].into_iter()
                ),
                Permission::Hold
            ));
        }
    }

    #[test]
    fn a_reset_can_shorten_an_unchanged_entry_and_an_edited_end_gets_a_new_reset() {
        let later = ResetTime::parse("2026-12-18T12:00:00Z").unwrap();
        let earlier = ResetTime::parse("2026-12-15T12:00:00Z").unwrap();
        let mut entry = PushThrough::new(
            None,
            EditTime::Seconds(earlier.instant.unix_timestamp() - 86_400),
        );
        for reading in [&later, &earlier, &later] {
            entry.observe(reading);
        }
        let edited = EditTime::Seconds(later.instant.unix_timestamp());
        entry.update(None, edited);
        assert!(matches!(entry.end(), End::Reset(reset) if reset == &earlier));
        entry.update(Some(later.clone()), edited);
        assert!(matches!(entry.end(), End::Until(until) if until == &later));
    }

    #[test]
    fn a_complete_gauge_response_keeps_its_reset_on_read_error() {
        let stdout =
            br#"[{"usage":{"secondary":{"usedPercent":1,"resetsAt":"2026-12-14T12:00:00Z"}}}]"#;
        let reading = Reading::from_output(
            stdout,
            b"gauge stderr".to_vec(),
            vec![io::Error::other("cleanup failure")],
            Err(ReadError::Io(io::Error::other("read failure"))),
        );
        assert!(
            matches!(reading.reset, Reset::Reported(reset) if reset.text == "2026-12-14T12:00:00Z")
        );
        let error = reading.used.err().unwrap().to_string();
        for cause in ["read failure", "gauge stderr", "cleanup failure"] {
            assert!(error.contains(cause), "{error}");
        }
    }
}
