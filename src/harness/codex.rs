//! Command-line defaults and the optional second source of a Codex result.

use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::error::Error;
use crate::worktree::{
    RESULT, SCHEMA,
    message::{Backup, Record},
};

/// Only the first positional argument can be the subcommand. In particular, `exec`
/// can itself be an option value or a prompt following `--`.
fn exec(args: &[String]) -> Option<(&[String], &[String])> {
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "exec" | "e" => return Some(args.split_at(args.len() - words.len())),
            "-" | "--" => return None,
            "-a"
            | "--ask-for-approval"
            | "-c"
            | "--config"
            | "-C"
            | "--cd"
            | "-i"
            | "--image"
            | "-m"
            | "--model"
            | "-p"
            | "--profile"
            | "-s"
            | "--sandbox"
            | "--add-dir"
            | "--enable"
            | "--disable"
            | "--effort"
            | "--env"
            | "--local-provider"
            | "--remote"
            | "--remote-auth-token-env" => {
                words.next()?;
            }
            // A switch, or an option with its value attached.
            option if option.starts_with('-') => {}
            _ => return None,
        }
    }
    None
}

/// Add defaults immediately after exec. An explicit last-message option keeps the
/// command intact and gives us a path to check after the worker exits.
pub(super) fn prepare<'a>(
    dir: &Path,
    command: &mut Command,
    args: &'a [String],
    lease_until: Option<u64>,
) -> Result<(&'a [String], Option<LastMessage>), Error> {
    if Path::new(command.get_program())
        .file_name()
        .is_none_or(|p| p != "codex")
    {
        return Ok((args, None));
    }
    let Some((prefix, options)) = exec(args) else {
        return Ok((args, None));
    };
    let mut schema = false;
    let mut words = options
        .iter()
        .map(String::as_str)
        .take_while(|s| *s != "--");
    while let Some(word) = words.next() {
        let path = if matches!(word, "-o" | "--output-last-message") {
            words.next()
        } else if let Some(name) = word
            .strip_prefix("-o=")
            .or_else(|| word.strip_prefix("-o"))
            .or_else(|| word.strip_prefix("--output-last-message="))
        {
            Some(name)
        } else {
            schema |= word == "--output-schema" || word.starts_with("--output-schema=");
            continue;
        };
        let last = match path {
            Some(name) if Path::new(name) != Path::new(RESULT) => {
                LastMessage::before(dir, &dir.join(name), lease_until)?
            }
            _ => None,
        };
        return Ok((args, last));
    }
    command.args(prefix).args(["--output-last-message", RESULT]);
    if !schema {
        command.args(["--output-schema", SCHEMA]);
    }
    Ok((options, None))
}

pub(super) struct LastMessage {
    path: PathBuf,
    before: Option<fs::Metadata>,
    record: Record,
    backup: Option<Backup>,
    _lock: File,
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, e)),
    }
}

impl LastMessage {
    fn before(dir: &Path, path: &Path, lease_until: Option<u64>) -> Result<Option<Self>, Error> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Ok(None);
        };
        let record = Record::lock(dir)?;
        // Lock the directory, since the file can be absent or replaced by rename.
        // Hold through collection so another claim cannot supply this one's result.
        fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        let parent = parent.canonicalize().map_err(|e| Error::io(parent, e))?;
        let lock = File::open(&parent).map_err(|e| Error::io(&parent, e))?;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::Error(e)) => return Err(Error::io(&parent, e)),
                Err(TryLockError::WouldBlock) => {
                    if lease_until.is_some_and(|end| crate::tokens::now() + super::LEFT >= end) {
                        return Err(Error::Input(format!(
                            "lease cutoff waiting for {}",
                            path.display()
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        }
        let path = parent.join(name);
        let before = metadata(&path)?;
        if before.as_ref().is_some_and(|meta| !meta.is_file()) {
            return Ok(None);
        }
        let backup = record.save(dir, &path, before.as_ref())?;
        Ok(Some(Self {
            path,
            before,
            record,
            backup,
            _lock: lock,
        }))
    }

    pub(super) fn collect(self, dir: &Path, needed: bool) -> Result<Option<Vec<u8>>, Error> {
        let stamp = |m: &fs::Metadata| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec());
        let after = metadata(&self.path)?;
        let changed = self.before.as_ref().map(stamp) != after.as_ref().map(stamp);
        let message = (needed && changed && after.is_some_and(|m| m.is_file()))
            .then(|| fs::read(&self.path).map_err(|e| Error::io(&self.path, e)))
            .transpose();
        if let Some(backup) = self.backup {
            self.record.finish(dir, backup, changed)?;
        }
        message
    }
}
