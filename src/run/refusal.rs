//! A detached worker can outlive the loop. Keep a record per refused launch,
//! including adjudicators (which have no API start), before reporting to the API. The lines on
//! how many commands a worker's own judge refused reach the loop's log through the same folder.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use super::gauge::Account;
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

/// Passed only to loop children.
#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Watch {
    path: PathBuf,
    account: String,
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
            hold: match refusal {
                Refusal::SignedOut => Hold::SignedOut,
                Refusal::Usage(_) => Hold::Retry,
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

#[derive(Deserialize, Serialize)]
struct Record {
    account: String,
    at: SystemTime,
    used_tokens: bool,
    hold: Hold,
}

// New and Full are records left by workers and loops from before API admission.
// Only their timestamp matters now.
#[derive(Deserialize, Serialize)]
enum Hold {
    SignedOut,
    New(serde_json::Value),
    Full(serde_json::Value),
    Retry,
    Clean,
    Ended,
}

/// Where the workers of a loop with these settings leave it what `kind` names.
pub(super) fn folder(root: &Path, kind: &str, settings: &Path) -> Result<PathBuf, Error> {
    let settings = std::path::absolute(settings).map_err(|e| Error::io(settings, e))?;
    let key = format!("{}\0{}", crate::api::base()?, settings.display());
    Ok(root.join(kind).join(crate::git::sha256(key.as_bytes())))
}

pub(super) struct Refusals {
    pub(super) logins: Logins,
    dir: PathBuf,
    latest: BTreeMap<String, SystemTime>,
    ended: BTreeSet<PathBuf>,
}

impl Refusals {
    pub(super) fn open(root: &Path, settings: &Path) -> Result<Self, Error> {
        let dir = folder(root, "refusals", settings)?;
        fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        Ok(Self {
            logins: Logins::default(),
            dir,
            latest: BTreeMap::new(),
            ended: BTreeSet::new(),
        })
    }

    // Only the loop owning this pass writes the login notices. Workers leave
    // individual refusals, so one arriving during a probe still wins at start.
    pub(super) fn begin_pass(&mut self) -> Result<(), Error> {
        let samples = std::mem::take(&mut self.logins.samples);
        self.logins = setup::read(&self.dir.join("logins"))?
            .map(|(_, saved)| saved)
            .unwrap_or_default();
        self.logins.samples = samples;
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
            account,
        })
    }

    pub(super) fn latest(&self, account: &str) -> Option<SystemTime> {
        self.latest.get(account).copied()
    }

    /// Keep a later clean observation across restarts, including one made
    /// before the thirty minutes are up. A newer refusal starts over.
    pub(super) fn refresh(&mut self) -> Result<(), Error> {
        let logins = self.dir.join("logins");
        self.logins.save(&logins)?;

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
            match record.hold {
                Hold::SignedOut => {
                    let account = Account::parse(&record.account)
                        .map_err(|why| Error::Input(why.to_string()))?;
                    self.logins.refused(account);
                    self.logins.save(&logins)?;
                }
                Hold::Ended => {
                    self.ended.insert(path);
                    continue;
                }
                _ => {
                    let clean = self
                        .logins
                        .samples
                        .get(&record.account)
                        .is_some_and(|sample| {
                            sample.taken > record.at
                                && sample.reading.windows.iter().all(|w| w.used_percent < 100.)
                        });
                    if clean && !matches!(record.hold, Hold::Clean) {
                        record.hold = Hold::Clean;
                        setup::write(&path, &record)?;
                    }
                    if !matches!(record.hold, Hold::Clean)
                        || !now.duration_since(record.at).is_ok_and(|age| age >= RETRY)
                    {
                        let at = active.entry(record.account).or_insert(record.at);
                        *at = (*at).max(record.at);
                        continue;
                    }
                }
            }
            record.hold = Hold::Ended;
            setup::write(&path, &record)?;
            self.ended.insert(path);
        }
        self.latest = active;
        Ok(())
    }
}
