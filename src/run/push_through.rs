//! Keep the age and reset of unchanged entries across saves and runner restarts.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use super::gauge::{PushThrough, ResetTime};
use crate::error::Error;

pub(super) struct State {
    path: PathBuf,
    entries: BTreeMap<String, PushThrough>,
    save_status: SaveStatus,
    // Serializes reading, updating, and replacing the state for this settings file.
    _lock: File,
}

enum SaveStatus {
    Saved,
    Pending,
}

impl State {
    pub(super) fn open(settings: &Path, has_entries: bool) -> Result<Option<Self>, Error> {
        let settings = fs::canonicalize(settings).map_err(|e| Error::io(settings, e))?;
        let path = alongside(&settings, ".push-through.json");
        if !has_entries && !path.try_exists().map_err(|e| Error::io(&path, e))? {
            return Ok(None);
        }
        let lock_path = alongside(&settings, ".push-through.lock");
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| Error::io(&lock_path, e))?;
        lock.try_lock()
            .map_err(|e| Error::io(&lock_path, e.into()))?;
        let entries = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| json_error(&path, e))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(Error::io(&path, e)),
        };
        Ok(Some(Self {
            path,
            entries,
            save_status: SaveStatus::Saved,
            _lock: lock,
        }))
    }

    pub(super) fn reconcile(
        &mut self,
        seen: BTreeSet<&str>,
        valid: BTreeMap<&str, Option<ResetTime>>,
        written_at: i128,
    ) {
        // Fixing a bad entry that still names its account must not renew the
        // authorization unless its end changed or the entry was deleted.
        let count = self.entries.len();
        self.entries.retain(|name, _| seen.contains(name.as_str()));
        let mut changed = self.entries.len() != count;
        for (name, until) in valid {
            changed |= match self.entries.entry(name.to_owned()) {
                Entry::Occupied(mut entry) => entry.get_mut().update(until, written_at),
                Entry::Vacant(entry) => {
                    entry.insert(PushThrough::new(until, written_at));
                    true
                }
            };
        }
        if changed {
            self.save_status = SaveStatus::Pending;
        }
    }

    pub(super) fn observe(&mut self, account: &str, reset: &ResetTime) {
        if let Some(entry) = self.entries.get_mut(account)
            && entry.observe(reset)
        {
            self.save_status = SaveStatus::Pending;
        }
    }

    pub(super) fn into_entries(self) -> BTreeMap<String, PushThrough> {
        self.entries
    }

    pub(super) fn is_saved(&self) -> bool {
        matches!(self.save_status, SaveStatus::Saved)
    }

    pub(super) fn save(&mut self) -> Result<(), Error> {
        if self.is_saved() {
            return Ok(());
        }
        let parent = self
            .path
            .parent()
            .ok_or_else(|| Error::Input(format!("no directory for {}", self.path.display())))?;
        let file = tempfile::NamedTempFile::new_in(parent).map_err(|e| Error::io(parent, e))?;
        serde_json::to_writer(file.as_file(), &self.entries)
            .map_err(|e| json_error(&self.path, e))?;
        file.as_file()
            .sync_all()
            .map_err(|e| Error::io(file.path(), e))?;
        file.persist(&self.path)
            .map_err(|e| Error::io(&self.path, e.error))?;
        File::open(parent)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| Error::io(parent, e))?;
        self.save_status = SaveStatus::Saved;
        Ok(())
    }
}

fn alongside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn json_error(path: &Path, error: serde_json::Error) -> Error {
    Error::Input(format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_save_can_retry_with_its_observed_reset() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.toml");
        File::create(&settings).unwrap();
        let mut state = State::open(&settings, true).unwrap().unwrap();
        state.reconcile(
            BTreeSet::from(["codex"]),
            BTreeMap::from([("codex", None)]),
            0,
        );
        state.save().unwrap();

        let saved = state.path.with_extension("backup");
        fs::rename(&state.path, &saved).unwrap();
        fs::create_dir(&state.path).unwrap();
        let stamp = "2026-12-14T00:00:00Z";
        state.observe("codex", &ResetTime::parse(stamp).unwrap());
        let error = state.save().unwrap_err();
        assert!(matches!(error, Error::Io { .. }), "{error}");
        assert!(!state.is_saved());

        fs::remove_dir(&state.path).unwrap();
        fs::rename(&saved, &state.path).unwrap();
        state.save().unwrap();
        assert!(state.is_saved());
        let stored = fs::read_to_string(&state.path).unwrap();
        assert!(stored.contains(stamp), "{stored}");
    }
}
