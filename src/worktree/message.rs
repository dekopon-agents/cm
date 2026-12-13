//! A named Codex output inside the checkout is transient, even if cm dies before
//! collecting it. Keep the pre-launch state until restoration has finished.

use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Error;
use crate::{git, setup};

/// The claim stays in place even when Codex replaces the output or its
/// directory. Lock it before looking for a record and through collection.
/// The separate output-directory lock also covers writers in other checkouts.
pub(crate) struct Record {
    _claim: File,
    path: PathBuf,
}

impl Record {
    pub(crate) fn lock(dir: &Path) -> Result<Self, Error> {
        let path = dir.join(super::CLAIM);
        let mut claim = File::open(&path).map_err(|e| Error::io(&path, e))?;
        match claim.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(Error::WorkerRunning(path)),
            Err(TryLockError::Error(e)) => return Err(Error::io(&path, e)),
        }
        // Keep private recovery data out of the worker's output namespace.
        // Linked worktrees have separate Git directories.
        let mut bytes = Vec::new();
        claim
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io(&path, e))?;
        let git_dir = git::git(dir, &["rev-parse", "--absolute-git-dir"])?;
        Ok(Self {
            _claim: claim,
            path: Path::new(&git_dir).join(format!("cm-output-{}.json", git::sha256(&bytes))),
        })
    }

    /// The caller has resolved the output's parent directory. Only files that
    /// git add can pick up need to be restored.
    pub(crate) fn save(
        &self,
        dir: &Path,
        path: &Path,
        before: Option<&fs::Metadata>,
    ) -> Result<Option<Backup>, Error> {
        let root = dir.canonicalize().map_err(|e| Error::io(dir, e))?;
        let Ok(relative) = path.strip_prefix(root) else {
            return Ok(None);
        };
        if relative.starts_with(".cm") || relative.starts_with(".git") {
            return Ok(None);
        }
        let original = match before {
            Some(meta) => Original::File {
                bytes: fs::read(path).map_err(|e| Error::io(path, e))?,
                mode: meta.permissions().mode() & 0o777,
            },
            None => Original::Missing,
        };
        let backup = Backup {
            path: relative.to_owned(),
            original,
        };
        setup::write(&self.path, &backup)?;
        Ok(Some(backup))
    }

    pub(super) fn read(&self) -> Result<Option<Backup>, Error> {
        let Some((_, backup)) = setup::read::<Backup>(&self.path)? else {
            return Ok(None);
        };
        let path = &backup.path;
        if path.as_os_str().is_empty()
            || path.starts_with(".cm")
            || path.starts_with(".git")
            || path
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(Error::Input(format!(
                "invalid checkout output path {}",
                path.display()
            )));
        }
        Ok(Some(backup))
    }

    pub(crate) fn finish(&self, dir: &Path, backup: Backup, changed: bool) -> Result<(), Error> {
        if changed {
            backup.restore(dir)?;
        }
        fs::remove_file(&self.path).map_err(|e| Error::io(&self.path, e))
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Backup {
    pub(super) path: PathBuf,
    original: Original,
}

#[derive(Serialize, Deserialize)]
enum Original {
    Missing,
    File { bytes: Vec<u8>, mode: u32 },
}

impl Backup {
    /// A retry in another clone restores there, leaving the source untouched.
    pub(super) fn restore(&self, dir: &Path) -> Result<(), Error> {
        let mut path = dir.to_owned();
        // Never follow a link supplied by an interrupted worker or a new checkout.
        for part in &self.path {
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_symlink() => {
                    return Err(Error::Input(format!(
                        "cannot restore through symlink {}",
                        path.display()
                    )));
                }
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io(&path, e)),
            }
        }
        // Recreate instead of truncating a file the worker might have linked
        // elsewhere. A second interruption can replay the same record.
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io(&path, e)),
        }
        if let Original::File { bytes, mode } = &self.original {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
            }
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .map_err(|e| Error::io(&path, e))?;
            file.write_all(bytes)
                .and_then(|()| file.set_permissions(fs::Permissions::from_mode(mode & 0o777)))
                .map_err(|e| Error::io(&path, e))?;
        }
        Ok(())
    }
}

pub(crate) fn recover(dir: &Path) -> Result<(), Error> {
    let claim = dir.join(super::CLAIM);
    if !claim.try_exists().map_err(|e| Error::io(&claim, e))? {
        return Ok(());
    }
    let record = Record::lock(dir)?;
    if let Some(backup) = record.read()? {
        record.finish(dir, backup, true)?;
    }
    Ok(())
}
