//! Weekly gauges and start permissions for the runner.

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

const CODEX_CEILING: f64 = 95.0;
const CLAUDE_CEILING: f64 = 90.0;
const DEADLINE: Duration = Duration::from_secs(30);
const WEEK: i128 = 7 * 24 * 60 * 60;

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
#[derive(Clone, Debug, PartialEq, Eq)]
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

    fn second(&self) -> i128 {
        // Starts are authorized at whole-second resolution.
        i128::from(self.instant.unix_timestamp())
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

pub(super) struct PushThrough {
    until: Option<ResetTime>,
    written_at: i128,
    reset: Option<ResetTime>,
}

impl PushThrough {
    pub(super) fn new(until: Option<ResetTime>, written_at: i128) -> Self {
        Self {
            until,
            written_at,
            reset: None,
        }
    }

    pub(super) fn update(&mut self, until: Option<ResetTime>, written_at: i128) {
        if self.until != until {
            *self = Self::new(until, written_at);
        }
    }

    fn observe(&mut self, reset: &ResetTime) {
        if self
            .reset
            .as_ref()
            .is_none_or(|prior| reset.instant < prior.instant)
        {
            self.reset = Some(reset.clone());
        }
    }

    fn end(&self) -> End<'_> {
        let written_end = match &self.until {
            Some(until) => End::Until(until),
            None => End::Week(self.written_at + WEEK),
        };
        match &self.reset {
            Some(reset) if reset.second() < written_end.second() => End::Reset(reset),
            _ => written_end,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum End<'a> {
    Until(&'a ResetTime),
    Week(i128),
    Reset(&'a ResetTime),
}

impl End<'_> {
    fn second(self) -> i128 {
        match self {
            Self::Until(time) | Self::Reset(time) => time.second(),
            Self::Week(second) => second,
        }
    }
}

impl fmt::Display for End<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Until(until) => write!(f, "at the configured end {until}"),
            Self::Week(_) => f.write_str("one week after the settings edit"),
            Self::Reset(reset) => write!(f, "at the weekly reset {reset}"),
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
    used: f64,
    reset: Reset,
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
            Value::Null => Reset::Missing,
            Value::String(text) => match ResetTime::parse(text) {
                Ok(reset) => Reset::Reported(reset),
                Err(error) => Reset::Invalid(error),
            },
            _ => Reset::NotString,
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

pub(super) enum Permission<'a> {
    Start,
    PushThrough(End<'a>),
    Hold,
}

enum State {
    Checked {
        reading: Result<Reading, Failure>,
        announced: bool,
        expiry_reported: bool,
    },
    Held,
}

impl Gate {
    pub(super) async fn read(
        account: Account<'_>,
        profile_dir: Option<&Path>,
        push_through: Option<&mut PushThrough>,
    ) -> Self {
        let reading = read(profile_dir).await;
        if let Ok(reading) = &reading {
            match &reading.reset {
                Reset::Reported(reset) => {
                    if let Some(entry) = push_through {
                        entry.observe(reset);
                    }
                }
                Reset::Invalid(error) => eprintln!("cm run: {account}: invalid resetsAt: {error}"),
                Reset::NotString => eprintln!("cm run: {account}: resetsAt is not a time string"),
                Reset::Missing => {}
            }
        }
        Self(State::Checked {
            reading,
            announced: false,
            expiry_reported: false,
        })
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
        if reading.as_ref().is_ok_and(|value| value.used < ceiling) {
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
        let usage = match reading {
            Ok(value) => match &value.reset {
                Reset::Reported(reset) => format!("{}% weekly, reset {reset}", value.used),
                _ => format!("{}% weekly", value.used),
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
            let unread = match reading {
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
            let boundary = u64::try_from(until.second().min(reset.second())).unwrap();
            let mut entry = PushThrough::new(Some(until), 0);
            entry.observe(&reset);
            let mut gate = Gate(State::Checked {
                reading: Ok(Reading {
                    used: 99.0,
                    reset: Reset::Reported(reset),
                }),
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
        let mut entry = PushThrough::new(None, earlier.second() - 86_400);
        for reading in [&later, &earlier, &later] {
            entry.observe(reading);
        }
        entry.update(None, later.second());
        assert!(matches!(entry.end(), End::Reset(reset) if reset == &earlier));
        entry.update(Some(later.clone()), later.second());
        assert!(matches!(entry.end(), End::Until(until) if until == &later));
    }
}
