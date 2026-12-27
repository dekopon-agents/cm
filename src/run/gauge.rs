//! Read local gauge evidence. The API decides whether it permits a start.

use serde_json::Value;
use std::fmt;
use std::path::Path;
use std::process::ExitStatus;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

use crate::api::types::{QuotaSample, QuotaWindow};
use crate::spawn::{self, Class, Limit, Mode, Spec};
use crate::tokens;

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
    InvalidProfile(String),
}

impl fmt::Display for AccountError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidAccount(name) => {
                write!(f, "expected codex or claude:<profile>, got {name:?}")
            }
            Self::InvalidProfile(name) => write!(f, "refused Claude profile {name:?}"),
        }
    }
}

struct Usage {
    used: f64,
    reset: Option<u64>,
}

impl Usage {
    fn parse(value: &Value) -> Option<Self> {
        let used = value["usedPercent"].as_f64()?;
        let reset = value["resetsAt"].as_str().and_then(|text| {
            OffsetDateTime::parse(text, &Rfc3339)
                .inspect_err(|error| tracing::debug!(%error, "invalid gauge reset"))
                .ok()
                .map(|reset| reset.unix_timestamp().max(0) as u64)
        });
        Some(Self { used, reset })
    }

    fn window(self, name: &str) -> QuotaWindow {
        QuotaWindow {
            window: name.into(),
            used_percent: self.used,
            resets_at: self.reset,
        }
    }
}

struct Reading {
    five_hour: Option<Usage>,
    weekly: Option<Usage>,
}

impl Reading {
    fn from_json(stdout: &[u8]) -> Result<Self, ReadError> {
        let value: Value = serde_json::from_slice(stdout).map_err(ReadError::Json)?;
        let usage = &value[0]["usage"];
        let primary = &usage["primary"];
        let secondary = &usage["secondary"];
        let short = Usage::parse(primary);
        let week = Usage::parse(secondary);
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

pub(super) enum ReadError {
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

pub(super) enum Failure {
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

fn read(mut command: Spec, profile_dir: Option<&Path>) -> Result<Reading, Failure> {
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

pub(super) struct Unread {
    first: Failure,
    retry: Failure,
}

impl Unread {
    pub(super) fn window(&self) -> Window {
        match &self.retry {
            Failure::Answer {
                why: ReadError::MissingPercentage(window),
                ..
            } => *window,
            _ => Window::Weekly,
        }
    }
}

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}. On retry: {}", self.first, self.retry)
    }
}

pub(super) fn retry(dir: Option<&Path>, first: Failure) -> Result<QuotaSample, Box<Unread>> {
    tracing::debug!(error = %first, "retrying gauge");
    sample(dir).map_err(|retry| Box::new(Unread { first, retry }))
}

pub(super) fn sample(dir: Option<&Path>) -> Result<QuotaSample, Failure> {
    sample_with(Spec::new("codexbar"), dir)
}

pub(super) fn sample_with(command: Spec, dir: Option<&Path>) -> Result<QuotaSample, Failure> {
    let reading = read(command, dir)?;
    let windows = [
        reading.five_hour.map(|u| u.window("five_hour")),
        reading.weekly.map(|u| u.window("weekly")),
    ]
    .into_iter()
    .flatten()
    .collect();
    Ok(QuotaSample {
        read_at: tokens::now(),
        windows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(usage: Value) -> Result<Reading, ReadError> {
        Reading::from_json(json!([{"usage": usage}]).to_string().as_bytes())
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
}
