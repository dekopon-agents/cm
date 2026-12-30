//! Two immutable records per invocation. The start stays locked while the writer
//! can still publish a receipt. Process death releases the lock without cleanup.

use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{Ends, Launch, Ran, evidence::Evidence};
use crate::api::types::{CardKind, EngineRow, Pin, RecipePin};
use crate::file_lock::FileLock;
use crate::spend::Kit;
use crate::{Ctx, Error, Id, setup, tokens};

#[derive(Serialize, Deserialize)]
struct Start {
    attempt: Id,
    started_at: u64,
    epoch: String,
    lane: String,
    card: Option<String>,
    card_kind: Option<CardKind>,
    launch: Option<String>,
    #[serde(flatten)]
    stage: Stage,
    requested: Option<EngineRow>,
    pins: Vec<RecipePin>,
    packet_sha256: String,
    /// The bytes sent after the packet. Absent from a record an older cm wrote.
    #[serde(default)]
    added_bytes: Option<usize>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
enum Stage {
    Worker {
        generation: u64,
        retry_of: Option<Id>,
    },
    Adjudication {
        generation: u64,
        opened: Option<u64>,
    },
    Review,
    Draft {
        check: String,
    },
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Status {
    Running,
    Interrupted,
    Held,
    SpawnFailed,
    Terminal {
        outcome: Outcome,
        evidence: Box<Evidence>,
    },
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Exit(i32),
    Signal(i32),
    Cutoff,
    Cancelled,
    WaitFailed,
}

impl From<Result<&Ran, &Error>> for Outcome {
    fn from(result: Result<&Ran, &Error>) -> Self {
        match result {
            Ok(Ran::Exited(status)) => match (status.code(), status.signal()) {
                (Some(code), _) => Self::Exit(code),
                (_, Some(signal)) => Self::Signal(signal),
                _ => Self::WaitFailed,
            },
            Ok(Ran::Cut { .. }) => Self::Cutoff,
            Ok(Ran::Cancelled) => Self::Cancelled,
            Err(_) => Self::WaitFailed,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    ended_at: u64,
    #[serde(flatten)]
    status: Status,
}

pub(super) struct Attempt {
    pub(super) id: Id,
    root: PathBuf,
    _lock: FileLock,
}

fn root() -> Result<PathBuf, Error> {
    Ok(setup::state_root()?.join("attempts"))
}

fn requested(kit: &Kit) -> EngineRow {
    EngineRow {
        harness: kit.harness.clone(),
        model: kit.model.clone(),
        effort: kit.effort.clone(),
    }
}

fn ordinary_pins(pins: &[Pin]) -> Vec<RecipePin> {
    pins.iter()
        .map(|pin| RecipePin {
            reference: pin.reference.clone(),
            hash: pin.hash.clone(),
            repository: None,
        })
        .collect()
}

pub(super) fn begin(launch: Launch<'_>, ends: Ends<'_>, packet_sha256: &str) -> Option<Attempt> {
    let (stage, requested, pins) = match ends {
        Ends::WithResult {
            generation,
            retry_of,
            kit,
            pins,
            ..
        } => (
            Stage::Worker {
                generation,
                retry_of: retry_of.cloned(),
            },
            kit.map(requested),
            ordinary_pins(pins),
        ),
        Ends::WithWrite {
            generation,
            opened,
            kit,
            pins,
            ..
        } => (
            Stage::Adjudication { generation, opened },
            Some(requested(kit)),
            ordinary_pins(pins),
        ),
        Ends::Private { .. } => return None,
        Ends::Review { kit, .. } => (Stage::Review, Some(requested(kit)), Vec::new()),
        Ends::Draft {
            check,
            engine,
            pins,
            ..
        } => (
            Stage::Draft {
                check: check.to_owned(),
            },
            Some(engine.clone()),
            pins.to_vec(),
        ),
    };
    let write = || {
        let attempt = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
        let start = Start {
            attempt,
            started_at: tokens::now(),
            epoch: launch.epoch.to_owned(),
            lane: launch.lane.to_owned(),
            card: launch.card.map(str::to_owned),
            card_kind: launch.card_kind,
            launch: launch.id.map(str::to_owned),
            stage,
            requested,
            pins,
            packet_sha256: packet_sha256.to_owned(),
            added_bytes: Some(ends.added().len()),
        };
        start.publish(root()?)
    };
    match write() {
        Ok(attempt) => Some(attempt),
        Err(error) => {
            eprintln!("cm: could not record harness attempt start: {error}");
            None
        }
    }
}

impl Start {
    fn publish(self, root: PathBuf) -> Result<Attempt, Error> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&root)
            .map_err(|e| Error::io(&root, e))?;
        let path = root.join(format!("{}.start", self.attempt));
        let (file, temp) = setup::prepared(&root, &self)?.into_parts();
        let lock = FileLock::lock(file).map_err(|e| Error::io(&path, e))?;
        temp.persist_noclobber(&path)
            .map_err(|e| Error::io(&path, e.error))?;
        Ok(Attempt {
            id: self.attempt,
            root,
            _lock: lock,
        })
    }
}

impl Attempt {
    pub(super) fn not_started(&self, error: &Error) {
        self.finish(match error {
            Error::WorkerStartHeld { .. } => Status::Held,
            _ => Status::SpawnFailed,
        });
    }

    pub(super) fn finish(&self, status: Status) {
        let receipt = Receipt {
            ended_at: tokens::now(),
            status,
        };
        if let Err(error) = self.record(&receipt) {
            eprintln!(
                "cm: could not record harness attempt {} ending: {error}",
                self.id
            );
        }
    }

    fn record(&self, receipt: &Receipt) -> Result<(), Error> {
        let path = self.root.join(format!("{}.end", self.id));
        match setup::prepared(&self.root, receipt)?.persist_noclobber(&path) {
            Ok(_) => Ok(()),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
                // The first receipt owns the timestamp, even on a later replay.
                match setup::read::<Receipt>(&path)? {
                    Some((_, first)) if first.status == receipt.status => Ok(()),
                    Some(_) => Err(Error::AttemptConflict(self.id.clone())),
                    None => Err(Error::io(&path, e.error)),
                }
            }
            Err(e) => Err(Error::io(&path, e.error)),
        }
    }
}

#[derive(Serialize)]
struct Row {
    #[serde(flatten)]
    start: Start,
    ended_at: Option<u64>,
    #[serde(flatten)]
    status: Status,
}

fn rows(root: &Path) -> Result<Vec<Row>, Error> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io(root, e)),
    };
    let mut rows = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| Error::io(root, e))?.path();
        if path.extension().is_none_or(|ext| ext != "start") {
            continue;
        }
        let file = File::open(&path).map_err(|e| Error::io(&path, e))?;
        let start: Start = serde_json::from_reader(&file)
            .map_err(|e| Error::Input(format!("{}: {e}", path.display())))?;
        // Check liveness first so a concurrent finish cannot look interrupted.
        let lock = match FileLock::try_lock_shared(file) {
            Ok(lock) => Some(lock),
            Err(TryLockError::WouldBlock) => None,
            Err(TryLockError::Error(e)) => return Err(Error::io(&path, e)),
        };
        let (ended_at, status) = match setup::read::<Receipt>(&path.with_extension("end"))? {
            Some((_, receipt)) => (Some(receipt.ended_at), receipt.status),
            None if lock.is_none() => (None, Status::Running),
            None => (None, Status::Interrupted),
        };
        rows.push(Row {
            start,
            ended_at,
            status,
        });
    }
    rows.sort_by(|a, b| {
        (a.start.started_at, a.start.attempt.as_str())
            .cmp(&(b.start.started_at, b.start.attempt.as_str()))
    });
    Ok(rows)
}

pub(crate) fn show(ctx: &Ctx) -> Result<(), Error> {
    let rows = rows(&root()?)?;
    ctx.show(&rows, || {
        rows.iter()
            .map(|row| {
                let start = &row.start;
                let who = match &start.stage {
                    Stage::Draft { check } => format!("check {check}"),
                    _ => format!("launch {}", start.launch.as_deref().unwrap_or("-")),
                };
                let status = match &row.status {
                    Status::Running => "running".to_owned(),
                    Status::Interrupted => "interrupted".to_owned(),
                    Status::Held => "held".to_owned(),
                    Status::SpawnFailed => "spawn_failed".to_owned(),
                    Status::Terminal { outcome, .. } => match outcome {
                        Outcome::Exit(code) => format!("terminal exit {code}"),
                        Outcome::Signal(signal) => format!("terminal signal {signal}"),
                        Outcome::Cutoff => "terminal cutoff".to_owned(),
                        Outcome::Cancelled => "terminal cancelled".to_owned(),
                        Outcome::WaitFailed => "terminal wait_failed".to_owned(),
                    },
                };
                format!(
                    "{} {} {} {who} {status}",
                    start.attempt, start.epoch, start.lane
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(root: &Path) -> Attempt {
        Start {
            attempt: Id::random().unwrap(),
            started_at: 1,
            epoch: "demo".into(),
            lane: "review".into(),
            card: None,
            card_kind: None,
            launch: None,
            stage: Stage::Draft {
                check: "check1".into(),
            },
            requested: None,
            pins: vec![],
            packet_sha256: crate::git::sha256(b"packet"),
            added_bytes: Some(0),
        }
        .publish(root.to_owned())
        .unwrap()
    }

    #[test]
    fn expired_authorization_closes_the_published_start_as_held() {
        let root = tempfile::tempdir().unwrap();
        let attempt = draft(root.path());
        attempt.not_started(&Error::WorkerStartHeld {
            lane: "review".parse().unwrap(),
            reason: "codex is held by the weekly gauge".into(),
        });
        let read = rows(root.path()).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].start.attempt, attempt.id);
        assert!(read[0].ended_at.is_some());
        assert!(matches!(read[0].status, Status::Held));
    }

    #[test]
    fn a_start_from_before_the_added_count_still_reads() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(format!("{}.start", draft(root.path()).id));
        let mut start: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let count = start.as_object_mut().unwrap().remove("added_bytes");
        assert_eq!(count, Some(0.into()));
        fs::write(&path, start.to_string()).unwrap();
        assert_eq!(rows(root.path()).unwrap()[0].start.added_bytes, None);
    }

    #[test]
    fn replay_preserves_the_first_receipt_and_reports_conflicts() {
        let root = tempfile::tempdir().unwrap();
        let attempt = draft(root.path());
        let mut receipt = Receipt {
            ended_at: 2,
            status: Status::Terminal {
                outcome: Outcome::Exit(0),
                evidence: Box::default(),
            },
        };
        attempt.record(&receipt).unwrap();
        let path = root.path().join(format!("{}.end", attempt.id));
        let first = fs::read(&path).unwrap();
        receipt.ended_at = 3;
        attempt.record(&receipt).unwrap();
        receipt.status = Status::SpawnFailed;
        assert!(
            matches!(attempt.record(&receipt), Err(Error::AttemptConflict(id)) if id == attempt.id)
        );
        assert_eq!(first, fs::read(&path).unwrap());
        let read = rows(root.path()).unwrap();
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].ended_at, Some(2));
        assert!(matches!(
            read[0].status,
            Status::Terminal {
                outcome: Outcome::Exit(0),
                ..
            }
        ));
    }
}
