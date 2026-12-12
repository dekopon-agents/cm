//! The setup outcome of one launch, published by cm before handing control to the harness.

use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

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
    Ready,
    Failed { stage: Stage, reason: String },
}

impl Outcome {
    pub(crate) fn failed(stage: Stage, error: &Error) -> Self {
        Self::Failed {
            stage,
            reason: error.to_string(),
        }
    }
}

pub(crate) fn path(logs: &Path, launch: &Id) -> PathBuf {
    logs.join(format!("{launch}.setup.json"))
}

/// The runner polls across passes. Rename the complete record in one step so
/// it can see either absence or a complete outcome even if cm is interrupted.
pub(crate) fn publish(path: Option<&Path>, outcome: &Outcome) {
    let Some(path) = path else {
        return;
    };
    let write = || -> Result<(), Error> {
        let bytes =
            serde_json::to_vec(outcome).map_err(|e| Error::Input(format!("setup outcome: {e}")))?;
        let part = path.with_extension(format!("part-{}", std::process::id()));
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
            eprintln!("cm: {}: {error}", part.display());
        }
        written
    };
    if let Err(error) = write() {
        eprintln!("cm: could not record worktree setup: {error}");
    }
}

pub(crate) fn read(path: &Path) -> Result<Option<(SystemTime, Outcome)>, Error> {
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
