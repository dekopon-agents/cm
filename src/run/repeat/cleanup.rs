//! Only a card's current standing ends retry recovery. A release, a submission
//! or a missing board row says nothing about the need for a previous clone.

use std::collections::{BTreeMap, btree_map::Entry};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use super::Pass;
use crate::Ctx;
use crate::api::types::StateView;
use crate::error::Error;
use crate::id::{Id, same};
use crate::run::{
    DUTY_FAILED, history,
    setup::{lock_log, log_path},
};
use crate::setup::{self, Outcome, Stage};
use crate::telemetry::Span;
use crate::worktree::{self, ClaimFile};

impl Pass<'_> {
    pub(super) async fn cleanup(&mut self, ctx: &Ctx, epoch: &Id, lineage: &str, trace: &Span) {
        let Ok(config) = self.config else { return };
        let mut finished = BTreeMap::new();
        let failed = |error| {
            trace.error(DUTY_FAILED);
            eprintln!("cm run: cleanup: {error}");
        };
        for (lane, settings) in &config.runner.lanes {
            let (Some(root), Some(logs)) = (settings.worktrees(), settings.logs.as_deref()) else {
                continue;
            };
            if logs.as_os_str().is_empty() {
                continue;
            }
            let entries = match fs::read_dir(root) {
                Ok(entries) => entries,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => {
                    failed(Error::io(root, e));
                    continue;
                }
            };
            for entry in entries {
                let attempt = match entry
                    .map_err(|e| Error::io(root, e))
                    .and_then(|entry| Attempt::open(entry, epoch, lane, logs))
                {
                    Ok(Some(attempt)) => attempt,
                    Ok(None) => continue,
                    Err(error) => {
                        failed(error);
                        continue;
                    }
                };
                if self.interrupted().await {
                    return;
                }
                let card = &attempt.file.card;
                let done = match finished.entry(card.to_ascii_lowercase()) {
                    Entry::Occupied(entry) => *entry.get(),
                    Entry::Vacant(entry) => {
                        let done = match is_finished(epoch, lineage, card).await {
                            Ok(done) => done,
                            Err(error) => {
                                failed(error);
                                false
                            }
                        };
                        entry.insert(done);
                        done
                    }
                };
                if done
                    && !self.interrupted().await
                    && let Err(error) = attempt.clean(ctx)
                {
                    failed(error);
                }
            }
        }
    }
}

async fn is_finished(epoch: &Id, lineage: &str, card: &str) -> Result<bool, Error> {
    let view = history::standing(epoch, card).await?;
    if !same(&view.line.card, card) || view.lineage != lineage {
        return Err(Error::BadReply {
            operation: "get_card",
            why: format!("expected {card} in the current epoch lineage"),
        });
    }
    Ok(matches!(
        view.detail.standing,
        StateView::DoneView(_)
            | StateView::JudgedView(_)
            | StateView::ForcedView(_)
            | StateView::CancelledView(_)
    ))
}

struct Attempt {
    dir: PathBuf,
    file: ClaimFile,
    log: fs::File,
    path: PathBuf,
}

fn real(path: &Path, check: fn(&fs::Metadata) -> bool) -> Result<bool, Error> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(check(&meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io(path, e)),
    }
}

impl Attempt {
    fn open(
        entry: fs::DirEntry,
        epoch: &Id,
        lane: &str,
        logs: &Path,
    ) -> Result<Option<Self>, Error> {
        let dir = entry.path();
        if !entry.file_type().map_err(|e| Error::io(&dir, e))?.is_dir()
            || !real(&dir.join(".cm"), fs::Metadata::is_dir)?
            || !real(&dir.join(worktree::CLAIM), fs::Metadata::is_file)?
            || !real(&dir.join(".git"), fs::Metadata::is_dir)?
        {
            return Ok(None);
        }
        let file = ClaimFile::read(&dir)?;
        if file.epoch != *epoch
            || !same(file.lane.as_str(), lane)
            || entry.file_name() != file.launch.as_str()
        {
            return Ok(None);
        }
        // Manual work uses the same directory layout and can record a start,
        // but only the loop supplies a setup outcome beside the launch log.
        let status = setup::path(logs, &file.launch);
        if !real(&status, fs::Metadata::is_file)?
            || !matches!(
                setup::read::<Outcome>(&status)?,
                Some((
                    _,
                    Outcome::Ready
                        | Outcome::Failed {
                            stage: Stage::AfterClaim,
                            ..
                        }
                ))
            )
        {
            return Ok(None);
        }
        let path = log_path(logs, &file.launch);
        let log = match lock_log(&path) {
            Ok(Some(log)) => log,
            Ok(None) => return Ok(None),
            Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if path
            .canonicalize()
            .map_err(|e| Error::io(&path, e))?
            .starts_with(dir.canonicalize().map_err(|e| Error::io(&dir, e))?)
        {
            return Err(Error::Input(format!(
                "{} holds its launch log",
                dir.display()
            )));
        }
        Ok(Some(Self {
            dir,
            file,
            log,
            path,
        }))
    }

    fn clean(&self, ctx: &Ctx) -> Result<(), Error> {
        let dir = &self.dir;
        let ClaimFile {
            lane, launch, card, ..
        } = &self.file;
        if let Some(reason) = worktree::retain(dir)? {
            // Persist the notice across restarts, but recheck on every pass.
            let notice = dir.join(".cm/cleanup-notified");
            match fs::File::create_new(&notice) {
                Ok(_) => {
                    eprintln!("cm run: kept lane={lane} launch={launch} card={card}: {reason}")
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(Error::io(&notice, e)),
            }
            return Ok(());
        }
        self.file.head(dir)?;
        // The descriptor can remain locked even if its name was removed or replaced.
        let path = &self.path;
        let held = self.log.metadata().map_err(|e| Error::io(path, e))?;
        let named = path.symlink_metadata().map_err(|e| Error::io(path, e))?;
        if (held.dev(), held.ino()) != (named.dev(), named.ino()) {
            return Err(Error::Stale(format!(
                "{} changed during cleanup",
                path.display()
            )));
        }
        fs::remove_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        ctx.show(
            &serde_json::json!({"removed":true,"lane":lane,"launch":launch,"card":card}),
            || format!("removed lane={lane} launch={launch} card={card}"),
        )
    }
}
