//! Weekly allowances from this pass's reading and the clock.

use std::fmt;
use std::path::Path;
use std::process::ExitStatus;

use serde::de::{
    Deserialize, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor,
};
use serde_json::Value;
use time::{Month, OffsetDateTime, UtcOffset, format_description::well_known::Rfc3339};

use crate::spawn::{self, Class, Limit, Mode, Spec};

const CODEX_CEILING: f64 = 95.0;
const CLAUDE_CEILING: f64 = 90.0;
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

    fn begun(&self, now: OffsetDateTime) -> bool {
        // Parsing truncates after nanoseconds. At an apparent tie, any
        // remaining nonzero digits put the opening beyond this clock tick.
        now > self.instant || (now == self.instant && self.fraction().len() <= 9)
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
    InvalidOutput(serde_json::Error),
}

impl fmt::Display for NoReset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("codexbar gave no resetsAt"),
            Self::Invalid(error) => write!(f, "invalid resetsAt: {error}"),
            Self::NotString => f.write_str("resetsAt is not a time string"),
            Self::GaugeUnread => f.write_str("the gauge was not read"),
            // A type error can quote the unexpected value from stdout.
            Self::InvalidOutput(error) if error.is_data() => write!(
                f,
                "unexpected codexbar JSON at line {} column {}",
                error.line(),
                error.column()
            ),
            Self::InvalidOutput(error) => write!(f, "invalid codexbar JSON: {error}"),
        }
    }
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
    now: OffsetDateTime,
) -> Result<End<'a>, Hold<'a>> {
    if !entry.from.begun(now) {
        return Err(Hold::NotBegun(&entry.from));
    }
    let own_end = entry.until.as_ref().map_or(
        End::WeekAfterFrom(entry.from.shifted(WEEK)),
        End::Configured,
    );
    // Keep the conservative whole-second cutoff for closing boundaries.
    let own_end_reached = now.unix_timestamp() >= own_end.second();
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
    if now.unix_timestamp() >= end.second() {
        Err(Hold::Ended(end))
    } else {
        Ok(end)
    }
}

struct Reading {
    used: Result<f64, Failure>,
    reset: Result<Timestamp, NoReset>,
}

/// When usage is unreadable, follow only [0].usage.secondary.resetsAt.
/// IgnoredAny skips numbers without requiring them to fit in an f64.
struct ResetPath(&'static [&'static str]);

impl<'de> DeserializeSeed<'de> for ResetPath {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Value, D::Error> {
        if self.0.is_empty() {
            Value::deserialize(deserializer)
        } else {
            deserializer.deserialize_map(self)
        }
    }
}

impl<'de> Visitor<'de> for ResetPath {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a codexbar weekly reading")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        let reset = seq.next_element_seed(self)?.unwrap_or_default();
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(reset)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut reset = Value::Null;
        while let Some(key) = map.next_key::<String>()? {
            if let Some((field, rest)) = self.0.split_first()
                && key == *field
            {
                reset = map.next_value_seed(ResetPath(rest))?;
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(reset)
    }
}

impl Reading {
    fn reset(value: &Value) -> Result<Timestamp, NoReset> {
        match value {
            Value::Null => Err(NoReset::Missing),
            Value::String(text) => Timestamp::parse_rfc3339(text).map_err(NoReset::Invalid),
            _ => Err(NoReset::NotString),
        }
    }

    fn reset_only(stdout: &[u8]) -> Result<Timestamp, NoReset> {
        let mut json = serde_json::Deserializer::from_slice(stdout);
        let reset = json
            .deserialize_seq(ResetPath(&["usage", "secondary", "resetsAt"]))
            .map_err(NoReset::InvalidOutput)?;
        json.end().map_err(NoReset::InvalidOutput)?;
        Self::reset(&reset)
    }

    fn failed(error: spawn::Failure, stdout: &[u8]) -> Self {
        let reset = if stdout.is_empty() {
            Err(NoReset::GaugeUnread)
        } else {
            Self::reset_only(stdout)
        };
        Self {
            used: Err(Failure::Run(error)),
            reset,
        }
    }

    fn from_output(out: std::process::Output) -> Self {
        // Even a failed command or a missing percentage can supply a reset
        // that ends an entry. Only a successful reading can authorize Codex.
        let parsed = serde_json::from_slice::<Value>(&out.stdout);
        let (used, reset) = match parsed {
            Ok(value) => {
                let weekly = &value[0]["usage"]["secondary"];
                let reset = Self::reset(&weekly["resetsAt"]);
                let used = if out.status.success() {
                    weekly["usedPercent"]
                        .as_f64()
                        .ok_or(ReadError::MissingPercentage)
                } else {
                    Err(ReadError::Exit(out.status))
                };
                (used, reset)
            }
            Err(error) => (
                Err(ReadError::Json(out.status, error)),
                Self::reset_only(&out.stdout),
            ),
        };
        Self {
            used: used.map_err(|why| Failure::Answer {
                why,
                stderr: out.stderr,
            }),
            reset,
        }
    }
}

enum ReadError {
    Exit(ExitStatus),
    Json(ExitStatus, serde_json::Error),
    MissingPercentage,
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exit(status) => write!(f, "codexbar exited with {status}"),
            Self::Json(status, error) => {
                if !status.success() {
                    write!(f, "codexbar exited with {status}. ")?;
                }
                write!(f, "invalid codexbar JSON: {error}")
            }
            Self::MissingPercentage => f.write_str("no number at usage.secondary.usedPercent"),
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

fn read(profile_dir: Option<&Path>) -> Reading {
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
    let mut stdout = Vec::new();
    match command.args(args.iter().copied()).start_preserving_stdout(
        &format!("codexbar {}", args.join(" ")),
        Mode::run(Class::Gauge),
        &mut stdout,
    ) {
        Ok(out) => Reading::from_output(out),
        Err(error) => Reading::failed(error, &stdout),
    }
}

pub(super) struct Gate {
    reading: Reading,
    command: &'static str,
    announced: bool,
}

pub(super) enum Permission {
    Start,
    PushThrough(String),
    Hold(WeeklyHold),
}

#[derive(Clone)]
pub(super) struct WeeklyHold {
    pub(super) detail: String,
    pub(super) refusal: Option<Refusal>,
}

/// The stable part of a refused entry. Gauge values and errors vary by pass.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct Refusal {
    from: String,
    until: Option<String>,
    kind: RefusalKind,
}

#[derive(Clone, PartialEq, Eq)]
enum RefusalKind {
    NotBegun,
    Ended,
    DifferentWeek,
    NoReset,
}

impl Gate {
    pub(super) fn read(account: Account<'_>, profile_dir: Option<&Path>) -> Self {
        Self::read_for("cm run", account, profile_dir)
    }

    pub(super) fn read_for(
        command: &'static str,
        account: Account<'_>,
        profile_dir: Option<&Path>,
    ) -> Self {
        let reading = read(profile_dir);
        // A completed command already reports a JSON error with its usage.
        if let (Err(reason @ (NoReset::Invalid(_) | NoReset::NotString)), _)
        | (Err(reason @ NoReset::InvalidOutput(_)), Err(Failure::Run(_))) =
            (&reading.reset, &reading.used)
        {
            eprintln!("{command}: {account}: {reason}");
        }
        Self {
            command,
            reading,
            announced: false,
        }
    }

    pub(super) fn permission(
        &self,
        account: Account<'_>,
        entry: Option<&PushThrough>,
        now: OffsetDateTime,
    ) -> Permission {
        let ceiling = account.ceiling();
        let Reading { used, reset } = &self.reading;
        if matches!(used, Ok(used) if *used < ceiling) {
            return Permission::Start;
        }
        let (refusal, explanation) = if let Some(entry) = entry {
            let (kind, explanation) = match check(account, entry, reset.as_ref(), now) {
                Ok(_) if used.is_err() && matches!(account, Account::Codex) => (
                    RefusalKind::NoReset,
                    ". push_through could not be tied to a week (Codex requires a readable gauge)"
                        .to_owned(),
                ),
                Ok(end) => return Permission::PushThrough(end.to_string()),
                Err(reason @ Hold::NoReset(_)) => (
                    RefusalKind::NoReset,
                    match &entry.until {
                        Some(until) => format!(". {reason}, configured end {until}"),
                        None => format!(". {reason}, from {}", entry.from),
                    },
                ),
                Err(reason @ Hold::NotBegun(_)) => (RefusalKind::NotBegun, format!(". {reason}")),
                Err(reason @ Hold::Ended(_)) => (RefusalKind::Ended, format!(". {reason}")),
                Err(reason @ Hold::DifferentWeek(_)) => {
                    (RefusalKind::DifferentWeek, format!(". {reason}"))
                }
            };
            let refusal = Refusal {
                from: entry.from.text.clone(),
                until: entry.until.as_ref().map(|until| until.text.clone()),
                kind,
            };
            (Some(refusal), explanation)
        } else {
            (None, String::new())
        };
        let usage = match used {
            Ok(used) => match reset {
                Ok(reset) => format!("{used}% weekly, reset {reset}"),
                Err(why) => format!("{used}% weekly, {why}"),
            },
            Err(error) => format!("weekly gauge unread: {error}"),
        };
        Permission::Hold(WeeklyHold {
            detail: format!("{usage}, ceiling {ceiling}%{explanation}"),
            refusal,
        })
    }

    pub(super) fn announce(&mut self, account: Account<'_>, end: String) {
        if !std::mem::replace(&mut self.announced, true) {
            let command = self.command;
            let unread = match &self.reading.used {
                Ok(_) => String::new(),
                Err(error) => format!(" (weekly gauge unread: {error})"),
            };
            eprintln!("{command}: {account} pushed through (push_through ends {end}){unread}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use time::Duration;

    const SECOND: Duration = Duration::SECOND;

    fn whole_second(time: &Timestamp) -> OffsetDateTime {
        time.instant.replace_nanosecond(0).unwrap()
    }

    #[test]
    fn an_out_of_range_number_cannot_hide_a_reset() {
        let entry = PushThrough {
            from: Timestamp::parse("2026-12-12").unwrap(),
            until: None,
        };
        let now = Timestamp::parse("2026-12-13").unwrap().instant;
        for (reset, reason) in [
            ("2026-12-12T23:00:00Z", "ended at the weekly reset"),
            ("2026-12-20T00:00:00Z", "week turned over"),
            ("2026-12-14T00:00:00Z", "requires a readable gauge"),
        ] {
            let stdout = format!(
                r#"[{{"usage":{{"secondary":{{"usedPercent":99,"other":1e400,"resetsAt":"{reset}"}}}}}},null]"#
            );
            let timeout = spawn::Failure::TimedOut {
                command: "codexbar".into(),
                limit: Limit::Run {
                    class: Class::Gauge,
                    effective: std::time::Duration::from_secs(30),
                },
                status: None,
                stderr: Vec::new(),
                cleanup: Vec::new(),
            };
            let exited = |status| {
                Reading::from_output(std::process::Output {
                    stdout: stdout.as_bytes().to_vec(),
                    stderr: Vec::new(),
                    status: ExitStatus::from_raw(status),
                })
            };
            for reading in [
                exited(0),
                exited(7 << 8),
                Reading::failed(timeout, stdout.as_bytes()),
            ] {
                assert!(reading.used.is_err());
                let gate = Gate {
                    reading,
                    command: "cm run",
                    announced: false,
                };
                for account in [Account::Claude("review"), Account::Codex] {
                    let decision = gate.permission(account, Some(&entry), now);
                    if account != Account::Codex && reason == "requires a readable gauge" {
                        assert!(
                            matches!(decision, Permission::PushThrough(end) if end.contains(reset))
                        );
                    } else {
                        let Permission::Hold(hold) = decision else {
                            panic!("{account} started despite {reset}");
                        };
                        assert!(hold.detail.contains(reason), "{}", hold.detail);
                    }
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
                "ended at the configured end",
            ),
            (
                "2026-12-14T12:30:00Z",
                "2026-12-14T12:00:00Z",
                "ended at the weekly reset",
            ),
            (
                "2026-12-14T12:00:00.500Z",
                "2026-12-14T12:30:00Z",
                "ended at the configured end",
            ),
            (
                "2026-12-14T12:30:00Z",
                "2026-12-14T12:00:00.500Z",
                "ended at the weekly reset",
            ),
            (
                "2026-12-14T07:00:00.500-05:00",
                "2026-12-14T12:30:00Z",
                "ended at the configured end",
            ),
        ] {
            let entry = PushThrough {
                from: Timestamp::parse("2026-12-12").unwrap(),
                until: Some(Timestamp::parse(until).unwrap()),
            };
            let until = entry.until.as_ref().unwrap();
            let reset = Timestamp::parse(reset).unwrap();
            let earlier = if until.instant < reset.instant {
                until
            } else {
                &reset
            };
            let boundary = whole_second(earlier);
            assert!(check(Account::Codex, &entry, Ok(&reset), boundary - SECOND).is_ok());
            for now in [boundary, boundary + SECOND] {
                let line = match check(Account::Codex, &entry, Ok(&reset), now) {
                    Ok(_) => panic!("authorized a start after the earlier boundary {earlier}"),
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
    fn a_nonexistent_leap_second_in_resets_at_cannot_authorize_codex() {
        let entry = PushThrough {
            from: Timestamp::parse("2026-11-29").unwrap(),
            until: None,
        };
        let now = Timestamp::parse("2026-11-30").unwrap().instant;
        for text in ["2026-11-30T23:59:60Z", "2026-11-30T18:59:60-05:00"] {
            let stdout = format!(
                r#"[{{"usage":{{"secondary":{{"usedPercent":99,"resetsAt":"{text}"}}}}}}]"#
            );
            let reading = Reading::from_output(std::process::Output {
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
                status: ExitStatus::from_raw(0),
            });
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
    fn a_fractional_from_never_opens_early() {
        let reset = Timestamp::parse("2026-12-14").unwrap();
        let second = Timestamp::parse("2026-12-13T02:00:00Z").unwrap().instant;
        for account in [Account::Codex, Account::Claude("review")] {
            for (from, first_tick) in [
                ("2026-12-13T02:00:00.900Z", 900_000_000),
                ("2026-12-12T21:00:00.9000000000-05:00", 900_000_000),
                ("2026-12-13T02:00:00.9000000001Z", 900_000_001),
            ] {
                let entry = PushThrough {
                    from: Timestamp::parse(from).unwrap(),
                    until: None,
                };
                let opens = second + Duration::nanoseconds(first_tick);
                for now in [second, opens - Duration::NANOSECOND] {
                    assert!(
                        matches!(
                            check(account, &entry, Ok(&reset), now),
                            Err(Hold::NotBegun(_))
                        ),
                        "{from} at {now}"
                    );
                }
                assert!(check(account, &entry, Ok(&reset), opens).is_ok(), "{from}");
            }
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
        let from = entry.from.instant;
        assert!(matches!(
            check(codex, &entry, Ok(&reset), from - SECOND),
            Err(Hold::NotBegun(_))
        ));
        for now in [from, from + SECOND] {
            assert!(matches!(
                check(codex, &entry, Ok(&reset), now),
                Ok(End::Reset(_))
            ));
        }

        let boundary = whole_second(&reset);
        assert!(check(codex, &entry, Ok(&reset), boundary - SECOND).is_ok());
        for now in [boundary, boundary + SECOND] {
            assert!(matches!(
                check(codex, &entry, Ok(&reset), now),
                Err(Hold::Ended(End::Reset(_)))
            ));
        }

        let claude = Account::Claude("review");
        let until = whole_second(entry.until.as_ref().unwrap());
        assert!(matches!(
            check(claude, &entry, Err(&NoReset::Missing), until - SECOND),
            Ok(End::Configured(_))
        ));
        for now in [until, until + SECOND] {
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
        let boundary = whole_second(&reset);
        assert!(matches!(
            check(Account::Codex, &entry, Ok(&reset), boundary - SECOND),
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
            let hold = check(Account::Codex, &entry, Ok(&reset), boundary - SECOND).unwrap_err();
            assert!(matches!(hold, Hold::DifferentWeek(_)));
            assert!(hold.to_string().contains(week_began), "{hold}");
        }
    }
}
