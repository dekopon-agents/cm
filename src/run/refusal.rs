//! A detached worker can outlive the loop. Keep a record per refused launch,
//! including adjudicators (which have no API start), before reporting to the API.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::gauge::{Account, Windows};
use crate::error::Error;
use crate::id::Id;
use crate::setup;

const RETRY: Duration = Duration::from_secs(30 * 60);

/// Passed only to loop children. Keep the full window the loop saw at launch
/// in case the next read fails, or the loop restarts before it sees the refusal.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Watch {
    path: PathBuf,
    account: String,
    window: Option<Window>,
}

impl Watch {
    pub(super) fn argument(&self) -> Result<String, Error> {
        serde_json::to_string(self).map_err(|error| Error::Input(error.to_string()))
    }

    pub(crate) fn refused(&self, used_tokens: bool) {
        let at = SystemTime::now();
        let record = Record {
            account: self.account.clone(),
            at,
            used_tokens,
            // A stale gauge from a previous window cannot immediately release a new refusal.
            hold: Hold::New(
                self.window
                    .filter(|w| w.reset.is_none_or(|reset| reset > at)),
            ),
        };
        if let Err(error) = setup::write(&self.path, &record) {
            super::logging::diagnostic!("cm: cannot record usage refusal: {error}");
        }
    }
}

#[derive(Clone, Copy, PartialEq, Deserialize, Serialize)]
struct Window {
    reset: Option<SystemTime>,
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
    New(Option<Window>),
    Window(Window),
    Retry,
    Ended,
}

impl Record {
    fn update(&mut self, reading: Option<Windows>, now: SystemTime) {
        let previous = match self.hold {
            Hold::Ended => return,
            Hold::Window(window) => Some(window),
            Hold::New(window) => window,
            Hold::Retry => None,
        };
        // Once expired, a later high reading can't bring this launch back.
        self.hold = match (previous, reading) {
            (Some(window), _) if window.reset.is_some_and(|reset| now >= reset) => Hold::Ended,
            (Some(_), Some(Windows::BelowLimit)) => Hold::Ended,
            (Some(window), Some(Windows::Full(reset))) => Hold::Window(Window {
                reset: window.reset.max(reset),
            }),
            (Some(window), None) => Hold::Window(window),
            (None, _) if now >= self.at + RETRY => Hold::Ended,
            (None, Some(Windows::Full(reset))) if reset.is_none_or(|end| end > now) => {
                Hold::Window(Window { reset })
            }
            (None, _) => Hold::Retry,
        };
    }

    fn end(&self) -> Option<SystemTime> {
        match self.hold {
            Hold::Window(window) => window.reset,
            _ => Some(self.at + RETRY),
        }
    }
}

pub(super) struct Refusals {
    dir: PathBuf,
    // Never apply an old low reading to a newer refusal.
    readings: BTreeMap<String, (SystemTime, Windows)>,
    held: BTreeSet<String>,
    ended: BTreeSet<PathBuf>,
}

impl Refusals {
    pub(super) fn open(root: &Path, settings: &Path) -> Result<Self, Error> {
        let settings = std::path::absolute(settings).map_err(|e| Error::io(settings, e))?;
        let key = crate::git::sha256(
            format!("{}\0{}", crate::api::base()?, settings.display()).as_bytes(),
        );
        let dir = root.join("refusals").join(key);
        fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        Ok(Self {
            dir,
            readings: BTreeMap::new(),
            held: BTreeSet::new(),
            ended: BTreeSet::new(),
        })
    }

    pub(super) fn watch(&self, launch: &Id, account: Account<'_>) -> Watch {
        let account = account.to_string();
        Watch {
            path: self.dir.join(format!("{launch}.json")),
            window: match self.readings.get(&account) {
                Some((_, Windows::Full(reset))) => Some(Window { reset: *reset }),
                _ => None,
            },
            account,
        }
    }

    pub(super) fn exempt(&self, launch: &Id) -> Result<bool, Error> {
        let path = self.dir.join(format!("{launch}.json"));
        Ok(setup::read::<Record>(&path)?.is_some_and(|(_, record)| !record.used_tokens))
    }

    pub(super) fn observe(&mut self, account: Account<'_>, windows: Option<Windows>) {
        let name = account.to_string();
        if let Some(windows) = windows {
            self.readings.insert(name, (SystemTime::now(), windows));
        } else {
            self.readings.remove(&name);
        }
    }

    pub(super) fn held(&self, account: &str) -> bool {
        self.held.contains(account)
    }

    /// Recheck between starts too. A saved active hold has already been announced,
    /// and a saved end must survive a later high reading and a restart.
    pub(super) fn refresh(&mut self) -> Result<(), Error> {
        let mut held = BTreeSet::new();
        let mut new = BTreeMap::<String, Option<SystemTime>>::new();
        let now = SystemTime::now();
        let io = |error| Error::io(&self.dir, error);
        for entry in fs::read_dir(&self.dir).map_err(io)? {
            let path = entry.map_err(io)?.path();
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
                .map(|(_, windows)| *windows);
            record.update(reading, now);
            if before != record.hold {
                setup::write(&path, &record)?;
            }
            if matches!(record.hold, Hold::Ended) {
                self.ended.insert(path);
            } else if matches!(before, Hold::New(_)) {
                let end = record.end();
                new.entry(record.account)
                    .and_modify(|until| *until = (*until).zip(end).map(|(a, b)| a.max(b)))
                    .or_insert(end);
            } else {
                held.insert(record.account);
            }
        }
        for (account, until) in new {
            if held.insert(account.clone()) {
                let until = match until {
                    Some(time) => {
                        super::stamp(time::OffsetDateTime::from(time).unix_timestamp().max(0) as u64)
                    }
                    None => "the next reading below 100%".to_owned(),
                };
                tracing::info!(
                    account,
                    "cm run: {account} held until {until}: the vendor refused: usage limit"
                );
            }
        }
        self.held = held;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_window_can_clear_early_and_an_expired_hold_stays_ended() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let reset = at + RETRY * 2;
        for window in [None, Some(Window { reset: Some(reset) })] {
            let mut record = Record {
                account: "codex".into(),
                at,
                used_tokens: false,
                hold: Hold::New(window),
            };
            record.update(None, at);
            let last = at + RETRY - Duration::from_nanos(1);
            record.update(Some(Windows::BelowLimit), last);
            if window.is_some() {
                assert!(matches!(record.hold, Hold::Ended));
            } else {
                assert!(matches!(record.hold, Hold::Retry));
            }
            record.update(Some(Windows::Full(Some(reset))), at + RETRY);
            assert!(matches!(record.hold, Hold::Ended));
        }
    }
}
