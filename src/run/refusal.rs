//! A detached worker can outlive the loop. Keep a record per refused launch,
//! including adjudicators (which have no API start), before reporting to the API. The lines on
//! how many commands a worker's own judge refused reach the loop's log through the same folder.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::gauge::{Account, VendorWindow as Window, Windows};
use super::login::Logins;
use super::setup::log_path;
use crate::error::Error;
use crate::harness::Refusal;
use crate::id::Id;
use crate::permissions;
use crate::setup;
use crate::telemetry::Launch;

const RETRY: Duration = Duration::from_secs(30 * 60);

/// The extension of a worker's line on refused commands.
const COMMANDS: &str = "commands";

/// Passed only to loop children. Keep the windows the loop saw at launch
/// in case the next read fails, or the loop restarts before it sees the refusal.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Watch {
    path: PathBuf,
    account: String,
    windows: Windows,
    /// The launch's own log, where its harness prints what was refused.
    log: PathBuf,
}

impl Watch {
    pub(super) fn argument(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(|error| Error::Input(error.to_string()))
    }

    pub(crate) fn refused(&self, refusal: &Refusal, used_tokens: bool) {
        let at = SystemTime::now();
        let record = Record {
            account: self.account.clone(),
            at,
            used_tokens,
            // A stale gauge from a previous window cannot immediately release a new refusal.
            hold: match refusal {
                Refusal::SignedOut => Hold::SignedOut,
                Refusal::Usage(_) => Hold::New(self.windows.at(at)),
            },
        };
        if let Err(error) = setup::write(&self.path, &record) {
            super::logging::diagnostic!("cm: cannot record account refusal: {error}");
        }
    }

    /// Leaves the loop a line on a run with refused commands, and no part of a command: one can
    /// have a secret typed on it. One launch can make several attempts, each a run.
    pub(crate) fn commands(&self, count: u64, launch: Launch<'_>, attempt: Option<&Id>) {
        if count == 0 {
            return;
        }
        let card = launch.card.map(|card| format!(", card {card}"));
        let line = format!(
            "lane {}{}: its harness refused {}, printed in {}. {} is the place to allow them",
            launch.lane,
            card.unwrap_or_default(),
            permissions::commands(count),
            self.log.display(),
            permissions::FILE
        );
        let path = match attempt {
            Some(attempt) => (self.path).with_extension(format!("{attempt}.{COMMANDS}")),
            None => self.path.with_extension(COMMANDS),
        };
        if let Err(error) = setup::write(&path, &line) {
            eprintln!("cm: cannot leave the loop how many commands were refused: {error}");
        }
    }
}

/// Logs the line a worker left on refused commands, and takes it, so no later pass or loop
/// logs it again. It holds up no start.
fn log_commands(path: &Path) {
    let taken = setup::read::<String>(path).and_then(|line| {
        if let Some((_, line)) = line {
            tracing::info!("cm run: {line}");
        }
        fs::remove_file(path).map_err(|error| Error::io(path, error))
    });
    if let Err(error) = taken {
        super::logging::diagnostic!("cm run: cannot take what a worker was refused: {error}");
    }
}

impl Window {
    fn at(self, now: SystemTime) -> Self {
        match self {
            Self::Full(Some(reset)) if reset <= now => Self::Unknown,
            other => other,
        }
    }
}

impl Windows {
    fn at(self, now: SystemTime) -> Self {
        Self {
            primary: self.primary.at(now),
            weekly: self.weekly.at(now),
        }
    }

    fn full(self) -> bool {
        matches!(self.primary, Window::Full(_)) || matches!(self.weekly, Window::Full(_))
    }

    // A partial reading can add a full window or supply its missing reset.
    // Only a single reading below every known limit can end the hold early.
    fn cleared_by(self, reading: Self) -> bool {
        let below = |old, new| {
            new == Window::BelowLimit || (old == Window::Unknown && new == Window::Unknown)
        };
        below(self.primary, reading.primary) && below(self.weekly, reading.weekly)
    }

    fn end(self) -> Option<SystemTime> {
        match (self.primary, self.weekly) {
            (Window::Full(a), Window::Full(b)) => a.zip(b).map(|(a, b)| a.max(b)),
            (Window::Full(reset), _) | (_, Window::Full(reset)) => reset,
            _ => None,
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Record {
    account: String,
    at: SystemTime,
    used_tokens: bool,
    hold: Hold,
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
enum Hold {
    SignedOut,
    New(Windows),
    Full(Windows),
    Retry,
    Ended,
}

impl Record {
    fn update(&mut self, reading: Windows, now: SystemTime) {
        let previous = match self.hold {
            Hold::SignedOut | Hold::Ended => return,
            Hold::Full(windows) | Hold::New(windows) => windows,
            Hold::Retry => Windows::default(),
        };
        // Once expired, a later high reading can't bring this launch back.
        let current = previous.at(now);
        let reading = reading.at(now);
        self.hold = if previous.full() {
            if !current.full() || current.cleared_by(reading) {
                Hold::Ended
            } else {
                Hold::Full(Windows {
                    primary: current.primary.with_full(reading.primary),
                    weekly: current.weekly.with_full(reading.weekly),
                })
            }
        } else if now >= self.at + RETRY {
            Hold::Ended
        } else if reading.full() {
            Hold::Full(reading)
        } else {
            Hold::Retry
        };
    }

    fn end(&self) -> Option<SystemTime> {
        match self.hold {
            Hold::Full(windows) => windows.end(),
            _ => Some(self.at + RETRY),
        }
    }
}

/// Where the workers of a loop with these settings leave it what `kind` names.
pub(super) fn folder(root: &Path, kind: &str, settings: &Path) -> Result<PathBuf, Error> {
    let settings = std::path::absolute(settings).map_err(|e| Error::io(settings, e))?;
    let key = format!("{}\0{}", crate::api::base()?, settings.display());
    Ok(root.join(kind).join(crate::git::sha256(key.as_bytes())))
}

/// The loop owns the records and decides when a new gauge reading clears
/// a refusal. A separate service can check expiry, but must never consume
/// notices, rewrite a hold or clear it with a different login folder.
pub(super) fn operator_held(epoch: &Id, settings: &Path, account: &str) -> Result<bool, Error> {
    let dir = folder(&setup::state_dir(epoch)?, "refusals", settings)?;
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io(&dir, e)),
    };
    if setup::read::<Logins>(&dir.join("logins"))?
        .is_some_and(|(_, logins)| logins.signed_out(account))
    {
        return Ok(true);
    }
    let now = SystemTime::now();
    for entry in entries {
        let path = entry.map_err(|e| Error::io(&dir, e))?.path();
        if path.extension().is_some_and(|ext| ext == "json")
            && let Some((_, mut record)) = setup::read::<Record>(&path)?
            && record.account == account
        {
            record.update(Windows::default(), now);
            if record.hold != Hold::Ended {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) struct Refusals {
    pub(super) logins: Logins,
    dir: PathBuf,
    // Never apply an old low reading to a newer refusal.
    readings: BTreeMap<String, (SystemTime, Windows)>,
    held: BTreeSet<String>,
    ended: BTreeSet<PathBuf>,
}

impl Refusals {
    pub(super) fn open(root: &Path, settings: &Path) -> Result<Self, Error> {
        let dir = folder(root, "refusals", settings)?;
        fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        Ok(Self {
            logins: Logins::default(),
            dir,
            readings: BTreeMap::new(),
            held: BTreeSet::new(),
            ended: BTreeSet::new(),
        })
    }

    // Only the loop owning this pass writes the login notices. Workers leave
    // individual refusals, so one arriving during a probe still wins at start.
    pub(super) fn begin_pass(&mut self) -> Result<(), Error> {
        self.logins = setup::read(&self.dir.join("logins"))?
            .map(|(_, saved)| saved)
            .unwrap_or_default();
        self.refresh()
    }

    pub(super) fn watch(
        &self,
        launch: &Id,
        account: Account<'_>,
        logs: &Path,
    ) -> Result<Watch, Error> {
        let account = account.to_string();
        let log = log_path(logs, launch);
        Ok(Watch {
            log: std::path::absolute(&log).map_err(|e| Error::io(&log, e))?,
            path: self.dir.join(format!("{launch}.json")),
            windows: self
                .readings
                .get(&account)
                .map(|(_, windows)| *windows)
                .unwrap_or_default(),
            account,
        })
    }

    pub(super) fn observe(&mut self, account: Account<'_>, windows: Windows) {
        self.readings
            .insert(account.to_string(), (SystemTime::now(), windows));
    }

    pub(super) fn held(&self, account: &str) -> bool {
        self.logins.signed_out(account) || self.held.contains(account)
    }

    /// Recheck between starts too. A saved active hold has already been announced,
    /// and a saved end must survive a later high reading and a restart.
    pub(super) fn refresh(&mut self) -> Result<(), Error> {
        // Compare the whole stretch before and after the refresh. A second refusal
        // or a better gauge reading may change the deadline after the first notice.
        let logins = self.dir.join("logins");
        self.logins.save(&logins)?;
        let mut announced = BTreeMap::new();
        let mut active = BTreeMap::new();
        let now = SystemTime::now();
        let io = |error| Error::io(&self.dir, error);
        for entry in fs::read_dir(&self.dir).map_err(io)? {
            let path = entry.map_err(io)?.path();
            if path.extension().is_some_and(|ext| ext == COMMANDS) {
                log_commands(&path);
                continue;
            }
            if self.ended.contains(&path) || path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let Some((_, mut record)) = setup::read::<Record>(&path)? else {
                continue;
            };
            let before = record.hold;
            let reading = self
                .readings
                .get(&record.account)
                .filter(|(at, _)| *at > record.at)
                .map(|(_, windows)| *windows)
                .unwrap_or_default();
            let old_end = record.end();
            if matches!(before, Hold::SignedOut) {
                let account =
                    Account::parse(&record.account).map_err(|why| Error::Input(why.to_string()))?;
                self.logins.refused(account);
                self.logins.save(&logins)?;
                record.hold = Hold::Ended;
            } else {
                record.update(reading, now);
            }
            if before != record.hold {
                setup::write(&path, &record)?;
            }
            if matches!(record.hold, Hold::Ended) {
                self.ended.insert(path);
                continue;
            }
            if !matches!(before, Hold::New(_)) {
                include(&mut announced, &record.account, old_end);
            }
            include(&mut active, &record.account, record.end());
        }
        for (account, end) in &active {
            let previous = announced.get(account);
            if previous == Some(end) {
                continue;
            }
            let until = match end {
                Some(time) => {
                    super::stamp(time::OffsetDateTime::from(*time).unix_timestamp().max(0) as u64)
                }
                None => "the next reading below 100%".to_owned(),
            };
            if previous.is_none() {
                tracing::info!(
                    account,
                    "cm run: {account} held until {until}: the vendor refused: usage limit"
                );
            } else {
                tracing::info!(
                    account,
                    "cm run: {account} usage hold updated, held until {until}"
                );
            }
        }
        self.held = active.into_keys().collect();
        Ok(())
    }
}

fn include(
    ends: &mut BTreeMap<String, Option<SystemTime>>,
    account: &str,
    end: Option<SystemTime>,
) {
    ends.entry(account.to_owned())
        .and_modify(|until| *until = (*until).zip(end).map(|(a, b)| a.max(b)))
        .or_insert(end);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_readings_cannot_combine_to_clear_both_limits() {
        let at = SystemTime::UNIX_EPOCH + RETRY;
        let reset = at + RETRY;
        let mut record = Record {
            account: "codex".into(),
            at,
            used_tokens: false,
            hold: Hold::New(Windows {
                primary: Window::Full(None),
                weekly: Window::Full(Some(reset)),
            }),
        };
        record.update(
            Windows {
                primary: Window::BelowLimit,
                weekly: Window::Unknown,
            },
            at,
        );
        record.update(
            Windows {
                primary: Window::Unknown,
                weekly: Window::BelowLimit,
            },
            at,
        );
        assert_eq!(record.end(), None);
        // The missing reset may later arrive for the same window.
        record.update(
            Windows {
                primary: Window::Full(Some(reset)),
                weekly: Window::Unknown,
            },
            at,
        );
        assert_eq!(record.end(), Some(reset));
        record.update(Windows::default(), reset);
        assert!(matches!(record.hold, Hold::Ended));
    }

    #[test]
    fn only_a_full_window_can_clear_early_and_an_expired_hold_stays_ended() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let reset = at + RETRY * 2;
        let full = Windows {
            primary: Window::Full(Some(reset)),
            weekly: Window::BelowLimit,
        };
        for windows in [Windows::default(), full] {
            let mut record = Record {
                account: "codex".into(),
                at,
                used_tokens: false,
                hold: Hold::New(windows),
            };
            record.update(Windows::default(), at);
            let last = at + RETRY - Duration::from_nanos(1);
            record.update(
                Windows {
                    primary: Window::BelowLimit,
                    weekly: Window::BelowLimit,
                },
                last,
            );
            if windows.full() {
                assert!(matches!(record.hold, Hold::Ended));
            } else {
                assert!(matches!(record.hold, Hold::Retry));
            }
            record.update(full, at + RETRY);
            assert!(matches!(record.hold, Hold::Ended));
        }
    }
}
