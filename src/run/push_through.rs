//! Keep the age and reset of unchanged entries across saves and runner restarts.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use super::gauge::{EditTime, PushThrough, ResetTime};
use crate::error::Error;

type Entries = BTreeMap<String, PushThrough>;

pub(super) struct State {
    path: PathBuf,
    entries: Entries,
    save_status: SaveStatus,
    // Serializes reading, updating, and replacing the state for this settings file.
    lock: File,
    lock_path: PathBuf,
    journal_len: u64,
}

enum SaveStatus {
    Saved,
    Pending,
    Journaled,
}

impl State {
    pub(super) fn open(settings: &Path, has_entries: bool) -> Result<Option<Self>, Error> {
        let settings = fs::canonicalize(settings).map_err(|e| Error::io(settings, e))?;
        let path = alongside(&settings, ".push-through.json");
        let lock_path = alongside(&settings, ".push-through.lock");
        if !has_entries
            && !path.try_exists().map_err(|e| Error::io(&path, e))?
            && !lock_path
                .try_exists()
                .map_err(|e| Error::io(&lock_path, e))?
        {
            return Ok(None);
        }
        let mut lock = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&lock_path)
            .map_err(|e| Error::io(&lock_path, e))?;
        lock.try_lock()
            .map_err(|e| Error::io(&lock_path, e.into()))?;
        let journal_len = lock
            .seek(SeekFrom::End(0))
            .and_then(|len| lock.seek(SeekFrom::Start(0)).map(|_| len))
            .map_err(|e| Error::io(&lock_path, e))?;
        let recovered = serde_json::Deserializer::from_reader(&mut lock)
            .into_iter::<Entries>()
            .try_fold(None, |_, snapshot| snapshot.map(Some))
            .map_err(|e| json_error(&lock_path, e))?;
        let (mut entries, save_status) = match recovered {
            Some(entries) => (entries, SaveStatus::Journaled),
            None => {
                let entries = match fs::read(&path) {
                    Ok(bytes) => {
                        serde_json::from_slice(&bytes).map_err(|e| json_error(&path, e))?
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => Entries::new(),
                    Err(e) => return Err(Error::io(&path, e)),
                };
                (entries, SaveStatus::Saved)
            }
        };
        for entry in entries.values_mut() {
            entry.normalize_reset();
        }
        Ok(Some(Self {
            path,
            entries,
            save_status,
            lock,
            lock_path,
            journal_len,
        }))
    }

    pub(super) fn reconcile(
        &mut self,
        seen: &BTreeSet<&str>,
        valid: &BTreeMap<&str, Option<ResetTime>>,
        written_at: EditTime,
    ) {
        // Fixing a bad entry that still names its account must not renew the
        // authorization unless its end changed or the entry was deleted.
        let count = self.entries.len();
        self.entries.retain(|name, _| seen.contains(name.as_str()));
        let mut changed = self.entries.len() != count;
        for (&name, until) in valid {
            changed |= match self.entries.entry(name.to_owned()) {
                Entry::Occupied(mut entry) => entry.get_mut().update(until.clone(), written_at),
                Entry::Vacant(entry) => {
                    entry.insert(PushThrough::new(until.clone(), written_at));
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

    pub(super) fn into_entries(self) -> Entries {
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
        // Preserve the latest snapshot in the existing lock file before replacing the
        // state file. This also works when the settings directory stops allowing writes.
        if matches!(self.save_status, SaveStatus::Pending) {
            let mut snapshot =
                serde_json::to_vec(&self.entries).map_err(|e| json_error(&self.lock_path, e))?;
            snapshot.push(b'\n');
            self.lock
                .set_len(self.journal_len)
                .and_then(|()| self.lock.write_all(&snapshot))
                .and_then(|()| self.lock.sync_all())
                .map_err(|e| Error::io(&self.lock_path, e))?;
            self.journal_len += snapshot.len() as u64;
            self.save_status = SaveStatus::Journaled;
        }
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
        self.lock
            .set_len(0)
            .map_err(|e| Error::io(&self.lock_path, e))?;
        self.journal_len = 0;
        self.lock
            .sync_all()
            .map_err(|e| Error::io(&self.lock_path, e))?;
        self.save_status = SaveStatus::Saved;
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Deferred(BTreeMap<String, Observations>);

struct Observations {
    until: Option<ResetTime>,
    resets: Vec<ResetTime>,
}

impl Deferred {
    pub(super) fn reconcile(
        &mut self,
        seen: &BTreeSet<&str>,
        valid: &BTreeMap<&str, Option<ResetTime>>,
        state: Option<&mut State>,
    ) {
        self.0.retain(|name, observations| {
            seen.contains(name.as_str())
                && valid
                    .get(name.as_str())
                    .is_none_or(|until| *until == observations.until)
        });
        if let Some(state) = state {
            for &name in valid.keys() {
                if let Some(observations) = self.0.remove(name) {
                    for reset in &observations.resets {
                        state.observe(name, reset);
                    }
                }
            }
        } else {
            for (&name, until) in valid {
                self.0
                    .entry(name.to_owned())
                    .or_insert_with(|| Observations {
                        until: until.clone(),
                        resets: Vec::new(),
                    });
            }
        }
    }

    pub(super) fn observe(&mut self, account: &str, reset: &ResetTime) {
        // Keep the reports until we can compare them with the entry's original edit time.
        if let Some(observations) = self.0.get_mut(account)
            && !observations.resets.contains(reset)
        {
            observations.resets.push(reset.clone());
        }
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
            &BTreeSet::from(["codex"]),
            &BTreeMap::from([("codex", None)]),
            EditTime::Seconds(0),
        );
        state.save().unwrap();

        let saved = state.path.with_extension("backup");
        fs::rename(&state.path, &saved).unwrap();
        fs::create_dir(&state.path).unwrap();
        let stamp = "1970-01-02T00:00:00Z";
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

    #[test]
    fn an_interrupted_journal_write_cannot_reuse_the_old_state() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.toml");
        File::create(&settings).unwrap();
        let mut state = State::open(&settings, true).unwrap().unwrap();
        state.reconcile(
            &BTreeSet::from(["codex"]),
            &BTreeMap::from([("codex", None)]),
            EditTime::Seconds(0),
        );
        state.save().unwrap();
        state.lock.write_all(b"{\"codex\":").unwrap();
        drop(state);

        let Err(error) = State::open(&settings, true) else {
            panic!("reused state while a journal update was incomplete");
        };
        assert!(error.to_string().contains("EOF"), "{error}");
    }
}
