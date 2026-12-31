//! Says in the loop's log when the exports of cm's own spans start to fail, and when they arrive
//! again. Nearly all are made by workers, whose own logs nobody reads while all goes well.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use tokio::sync::mpsc::UnboundedReceiver;

use super::refusal::folder;
use super::setup::LogLock;
use crate::error::Error;
use crate::telemetry::{self, Exported};

pub(super) struct Traces {
    dir: PathBuf,
    /// The loop's own exports. None when this loop sends no traces.
    own: Option<UnboundedReceiver<Exported>>,
    files: BTreeMap<PathBuf, File>,
    /// How many exports failed since the last that arrived, by the collector's address: a worker
    /// of an earlier loop can still send to another one.
    failed: BTreeMap<String, u64>,
}

/// One worker's results. A live worker's file is read on every pass.
#[derive(Default)]
struct File {
    taken: usize,
    /// Its trouble is in the log already.
    said: bool,
}

impl Traces {
    pub(super) fn open(root: &Path, settings: &Path) -> Result<Self, Error> {
        let dir = folder(root, "trace-exports", settings)?;
        Ok(Self {
            own: telemetry::listen(&dir),
            dir,
            files: BTreeMap::new(),
            failed: BTreeMap::new(),
        })
    }

    /// Logs what changed since the last pass. Its own trouble holds up nothing.
    pub(super) fn refresh(&mut self) {
        let mut exports = Vec::new();
        while let Some(export) = self.own.as_mut().and_then(|own| own.try_recv().ok()) {
            exports.push(export);
        }
        match list(&self.dir) {
            Ok(paths) => {
                for path in paths {
                    self.take(path, &mut exports);
                }
            }
            Err(error) => say(self.files.entry(self.dir.clone()).or_default(), &error),
        }
        exports.sort_by_key(|export| export.at);
        for export in exports {
            self.count(export);
        }
    }

    fn take(&mut self, path: PathBuf, exports: &mut Vec<Exported>) {
        let file = self.files.entry(path.clone()).or_default();
        match file.take(&path, exports) {
            Ok(true) => {
                self.files.remove(&path);
            }
            Ok(false) => {}
            Err(error) => say(file, &error),
        }
    }

    fn count(&mut self, Exported { address, error, .. }: Exported) {
        match error {
            Some(error) => {
                let failed = self.failed.entry(address.clone()).or_default();
                *failed += 1;
                if *failed == 1 {
                    tracing::info!("cm run: traces don't arrive at {address}: {error}");
                }
            }
            None => {
                if let Some(failed) = self.failed.remove(&address) {
                    let exports = if failed == 1 { "export" } else { "exports" };
                    tracing::info!(
                        "cm run: traces arrive at {address} again, {failed} {exports} failed in \
                         between"
                    );
                }
            }
        }
    }
}

fn say(file: &mut File, error: &Error) {
    if !std::mem::replace(&mut file.said, true) {
        tracing::info!("cm run: cannot take how an agent's trace exports ended: {error}");
    }
}

fn list(dir: &Path) -> Result<Vec<PathBuf>, Error> {
    let io = |error| Error::io(dir, error);
    match fs::read_dir(dir) {
        Ok(entries) => entries.map(|entry| Ok(entry.map_err(io)?.path())).collect(),
        // No worker has been given a file yet.
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(io(error)),
    }
}

impl File {
    /// Adds the results not taken before. Once the worker has ended, removes the file and returns
    /// true.
    fn take(&mut self, path: &Path, exports: &mut Vec<Exported>) -> Result<bool, Error> {
        let read = || fs::read_to_string(path).map_err(|e| Error::io(path, e));
        let invalid = |e| Error::Input(format!("{}: {e}", path.display()));
        let mut text = read()?;
        let log: PathBuf =
            serde_json::from_str(text.lines().next().unwrap_or_default()).map_err(invalid)?;
        let ended = match LogLock::Shared.take(&log) {
            Ok(lock) => Ok(lock.is_some()),
            Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => Ok(true),
            Err(error) => Err(error),
        };
        if matches!(ended, Ok(true)) {
            // It can have left its last result since the first read.
            text = read()?;
        }
        // A worker killed as it wrote can leave part of a line, which counts for nothing.
        let whole = text.rsplit_once('\n').map_or("", |(whole, _)| whole);
        for line in whole.lines().skip(1 + self.taken) {
            self.taken += 1;
            exports.push(serde_json::from_str(line).map_err(invalid)?);
        }
        if ended? {
            fs::remove_file(path).map_err(|e| Error::io(path, e))?;
            return Ok(true);
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use super::*;

    const HERE: &str = "http://collector.invalid/v1/traces";

    fn export(at: u64, address: &str, error: Option<&str>) -> Exported {
        Exported {
            at: SystemTime::UNIX_EPOCH + Duration::from_secs(at),
            address: address.to_owned(),
            error: error.map(str::to_owned),
        }
    }

    fn traces(dir: &Path) -> Traces {
        Traces {
            dir: dir.join("results"),
            own: None,
            files: BTreeMap::new(),
            failed: BTreeMap::new(),
        }
    }

    /// A worker's file and its log, locked as long as the worker lives.
    fn worker(dir: &Path, name: &str, exports: &[Exported]) -> (PathBuf, fs::File) {
        let log = dir.join(format!("{name}.log"));
        let lock = fs::File::create(&log).unwrap();
        lock.lock().unwrap();
        let path = dir.join("results").join(name);
        fs::create_dir_all(dir.join("results")).unwrap();
        fs::write(&path, serde_json::to_string(&log).unwrap() + "\n").unwrap();
        leave(&path, exports);
        (path, lock)
    }

    fn leave(path: &Path, exports: &[Exported]) {
        let mut text = fs::read_to_string(path).unwrap();
        for export in exports {
            text += &(serde_json::to_string(export).unwrap() + "\n");
        }
        fs::write(path, text).unwrap();
    }

    #[test]
    fn a_live_workers_results_count_once_and_its_file_goes_when_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let mut traces = traces(dir.path());
        traces.refresh();
        let (path, lock) = worker(dir.path(), "one", &[export(1, HERE, Some("down"))]);
        for _ in 0..3 {
            traces.refresh();
            assert_eq!(traces.failed[HERE], 1);
        }
        leave(&path, &[export(2, HERE, Some("down"))]);
        traces.refresh();
        assert_eq!(traces.failed[HERE], 2);
        assert!(path.try_exists().unwrap());
        assert!(traces.files.contains_key(&path));
        // Its last result, then part of one: it was killed as it wrote.
        leave(&path, &[export(3, HERE, Some("down"))]);
        let cut = fs::read_to_string(&path).unwrap() + "{\"at\":";
        fs::write(&path, cut).unwrap();
        // A parallel fork can hold a copy until exec. With that copy open,
        // dropping the worker's handle alone would leave the log locked.
        let _inherited = lock.try_clone().unwrap();
        lock.unlock().unwrap();
        traces.refresh();
        assert_eq!(traces.failed[HERE], 3);
        assert!(!path.try_exists().unwrap());
        assert!(traces.files.is_empty());
    }

    #[test]
    fn overlapping_workers_are_taken_in_the_order_their_exports_ended() {
        let dir = tempfile::tempdir().unwrap();
        let mut traces = traces(dir.path());
        // Read file by file, either order would end with an outage of another length.
        let down = Some("down");
        let _one = worker(
            dir.path(),
            "one",
            &[export(1, HERE, down), export(4, HERE, down)],
        );
        let _two = worker(
            dir.path(),
            "two",
            &[export(2, HERE, down), export(3, HERE, None)],
        );
        traces.refresh();
        assert_eq!(traces.failed[HERE], 1);
    }

    #[test]
    fn a_collector_that_answers_does_not_end_the_outage_of_another() {
        let dir = tempfile::tempdir().unwrap();
        let mut traces = traces(dir.path());
        traces.count(export(1, HERE, Some("down")));
        traces.count(export(2, "http://other.invalid/", None));
        assert_eq!(traces.failed[HERE], 1);
        traces.count(export(3, HERE, None));
        assert!(traces.failed.is_empty());
    }

    #[test]
    fn a_file_that_cannot_be_read_holds_up_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let mut traces = traces(dir.path());
        let _live = worker(dir.path(), "two", &[export(1, HERE, Some("down"))]);
        let bad = dir.path().join("results/one");
        fs::write(&bad, "no path\n").unwrap();
        traces.refresh();
        traces.refresh();
        assert!(traces.files[&bad].said);
        assert_eq!(traces.failed[HERE], 1);
    }
}
