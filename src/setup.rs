//! The setup outcome of one launch. A reader can still report that it checked nothing.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::error::Error;
use crate::id::Id;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    BeforeClaim,
    AfterClaim,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "setup", rename_all = "snake_case")]
pub(crate) enum Outcome {
    /// An older cm's logs hold the aliases. It gave a claim back to learn its repository, or
    /// because its settings did not list the repository.
    #[serde(alias = "retry_base", alias = "unlisted")]
    Unclaimed,
    /// An older cm wrote the alias when a named run's ship found no merge queue.
    #[serde(alias = "no_queue")]
    Ready,
    /// In memory only. A successful checkout whose live worker can still
    /// replace Ready with SignedOut.
    #[serde(skip)]
    Working,
    Reading,
    /// Authentication failed before the worker could do anything. Neither
    /// break nor extend a streak of setup failures.
    SignedOut,
    Blocked {
        reason: String,
    },
    /// The claim's commit is not in the origin it was cloned from. Set up again, the claim
    /// would fetch the same commit from the same origin, so the loop pauses the lane.
    NotInOrigin {
        commit: String,
        origin: String,
    },
    Failed {
        stage: Stage,
        reason: String,
    },
}

impl Outcome {
    pub(crate) fn failed(stage: Stage, error: &Error) -> Self {
        match error {
            Error::NotInOrigin { commit, origin, .. } => Self::NotInOrigin {
                commit: commit.clone(),
                origin: origin.clone(),
            },
            _ => Self::Failed {
                stage,
                reason: error.to_string(),
            },
        }
    }
}

pub(crate) fn path(logs: &Path, launch: &Id) -> PathBuf {
    logs.join(format!("{launch}.setup.json"))
}

/// Let the next worker claim during checkout. This marker is independent of setup progress.
pub(crate) fn claimed(status: &Path) -> PathBuf {
    status.with_extension("claimed")
}

/// A detached worker can outlive its loop. Keep the stop request beside its
/// setup record so a new loop can reach it without signalling a recycled pid.
pub(crate) fn cancellation(status: &Path) -> PathBuf {
    status.with_extension("cancelled")
}

/// The line a merge worker leaves the loop's log: who merges the card. The loop takes it once.
pub(crate) fn merge_line(status: &Path) -> PathBuf {
    status.with_extension("merge")
}

/// The release reason for a report the API has already refused.
pub(crate) fn refusal(status: &Path) -> PathBuf {
    status.with_extension("refused")
}

pub(crate) fn state_dir(epoch: &Id) -> Result<PathBuf, Error> {
    Ok(state_root()?.join(epoch.as_str().to_ascii_lowercase()))
}

pub(crate) fn state_root() -> Result<PathBuf, Error> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .map(|base| base.join("cm"))
        .ok_or_else(|| Error::Input("HOME or XDG_STATE_HOME is needed for local history".into()))
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Alert {
    lane: String,
    count: u32,
    reason: String,
    at: SystemTime,
}

impl Alert {
    pub(crate) fn directory(state: &Path) -> Result<PathBuf, Error> {
        let service = crate::git::sha256(crate::api::base()?.as_bytes());
        Ok(state.join("setup-alerts").join(service))
    }

    /// Keep a threshold crossing even if the streak ends.
    pub(crate) fn record(
        dir: &Path,
        launch: &str,
        lane: &str,
        count: u32,
        reason: &str,
        at: SystemTime,
    ) -> Result<Option<Self>, Error> {
        let key: Id = launch.to_ascii_lowercase().parse().map_err(Error::Input)?;
        let path = dir.join(format!("{key}.json"));
        if read::<Self>(&path)?.is_some() {
            return Ok(None);
        }
        let alert = Self {
            lane: lane.to_owned(),
            count,
            reason: reason.to_owned(),
            at,
        };
        fs::create_dir_all(dir).map_err(|error| Error::io(dir, error))?;
        write(&path, &alert)?;
        Ok(Some(alert))
    }

    pub(crate) fn for_epoch(epoch: &Id) -> Result<Vec<Self>, Error> {
        let dir = Self::directory(&state_dir(epoch)?)?;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(Error::io(&dir, error)),
        };
        let mut alerts = BTreeMap::<String, Self>::new();
        for entry in entries {
            let path = entry.map_err(|error| Error::io(&dir, error))?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                match read::<Self>(&path) {
                    Ok(Some((_, alert))) => {
                        let key = alert.lane.to_ascii_lowercase();
                        if alerts
                            .get(&key)
                            .is_none_or(|previous| previous.at < alert.at)
                        {
                            alerts.insert(key, alert);
                        }
                    }
                    Ok(None) => {}
                    Err(error) => eprintln!("cm: cannot read setup alert: {error}"),
                }
            }
        }
        Ok(alerts.into_values().collect())
    }
}

impl fmt::Display for Alert {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: {} consecutive worktree setup failures: {}",
            self.lane, self.count, self.reason
        )
    }
}

/// The runner polls across passes. Rename the complete record in one step so
/// it can see either absence or a complete outcome even if cm is interrupted.
pub(crate) fn publish(path: Option<&Path>, outcome: &Outcome) {
    let Some(path) = path else {
        return;
    };
    if let Err(error) = write(path, outcome) {
        crate::run::logging::diagnostic!("cm: could not record worktree setup: {error}");
    }
}

// A killed writer can leave a private temporary file, never a partial observation.
pub(crate) fn prepared(
    root: &Path,
    record: &impl Serialize,
) -> Result<tempfile::NamedTempFile, Error> {
    let bytes = serde_json::to_vec(record).map_err(|e| Error::Input(e.to_string()))?;
    prepared_bytes(root, &bytes)
}

pub(crate) fn prepared_bytes(root: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile, Error> {
    let mut temp = tempfile::NamedTempFile::new_in(root).map_err(|e| Error::io(root, e))?;
    temp.write_all(bytes)
        .and_then(|()| temp.as_file().sync_all())
        .map_err(|e| Error::io(root, e))?;
    Ok(temp)
}

pub(crate) fn write(path: &Path, record: &impl Serialize) -> Result<(), Error> {
    let bytes =
        serde_json::to_vec(record).map_err(|e| Error::Input(format!("{}: {e}", path.display())))?;
    let nonce = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    let part = path.with_extension(format!("part-{nonce}"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part)
        .map_err(|e| Error::io(&part, e))?;
    let written = file
        .write_all(&bytes)
        .map_err(|e| Error::io(&part, e))
        .and_then(|()| fs::rename(&part, path).map_err(|e| Error::io(path, e)));
    if written.is_err()
        && let Err(error) = fs::remove_file(&part)
    {
        crate::run::logging::diagnostic!("cm: {}: {error}", part.display());
    }
    written
}

pub(crate) fn read<T: DeserializeOwned>(path: &Path) -> Result<Option<(SystemTime, T)>, Error> {
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(Error::io(path, error)),
    };
    let mut text = Vec::new();
    file.read_to_end(&mut text)
        .map_err(|e| Error::io(path, e))?;
    let outcome = serde_json::from_slice(&text)
        .map_err(|e| Error::Input(format!("{}: {e}", path.display())))?;
    let at = file
        .metadata()
        .and_then(|meta| meta.modified())
        .map_err(|e| Error::io(path, e))?;
    Ok(Some((at, outcome)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_claim_an_older_cm_gave_back_over_its_repository_reads_as_unclaimed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("launch.setup.json");
        for record in [
            r#"{"setup":"retry_base","card":"x","repository":"a/x"}"#,
            r#"{"setup":"unlisted","repository":"a/x"}"#,
        ] {
            fs::write(&path, record).unwrap();
            let read = read::<Outcome>(&path);
            assert!(
                matches!(read, Ok(Some((_, Outcome::Unclaimed)))),
                "{record}"
            );
        }
    }

    #[test]
    fn a_missing_queue_an_older_cm_recorded_reads_as_ready() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("launch.setup.json");
        fs::write(&path, r#"{"setup":"no_queue","reason":"no merge queue"}"#).unwrap();
        let read = read::<Outcome>(&path);
        assert!(matches!(read, Ok(Some((_, Outcome::Ready)))));
    }
}
