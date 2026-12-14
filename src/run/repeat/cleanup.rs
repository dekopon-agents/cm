//! Reclaim debug builds only after both the card and its worker have finished.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::Duration;

use rustix::fs::{CWD, RenameFlags, renameat_with};

use super::{History, Interrupt, Lane, Pass, SHIP, history};
use crate::api::types::StateView;
use crate::error::Error;
use crate::id::{Id, same};
use crate::setup;
use crate::worktree::ClaimFile;

impl Pass<'_> {
    pub(super) async fn clear_debug(
        &mut self,
        epoch: &Id,
        lineage: &str,
        claims: &history::History,
    ) {
        let Ok(config) = self.config else { return };
        for start @ (lane, launch, card) in self.history.claimed_starts(claims) {
            let Some(root) = config.runner.lane(lane).and_then(Lane::worktrees) else {
                continue;
            };
            if same(lane, SHIP) {
                continue;
            }
            if let Err(error) =
                clear_clone(self.history, root, epoch, lineage, start, self.interrupt).await
            {
                tracing::info!(lane, %launch, card, "cm run: cannot clear debug: {error}");
            }
            if matches!(self.interrupt, Interrupt::Stopped) {
                break;
            }
        }
    }
}

async fn clear_clone(
    history: &History,
    root: &Path,
    epoch: &Id,
    lineage: &str,
    (lane, launch, card): (&str, &Id, &str),
    interrupt: &mut Interrupt,
) -> Result<(), Error> {
    let dir = root.join(launch.as_str());
    let target = dir.join("target");
    let cm = dir.join(".cm");
    let debug = target.join("debug");
    let old = cm.join("old-debug");
    if metadata(&old)?.is_none() && metadata(&debug)?.is_none() {
        return Ok(());
    }
    let locks = history.lock_logs(lane, launch)?;
    if locks.is_empty() || interrupt.wait(Duration::ZERO).await {
        return Ok(());
    }
    // A submission or ask ends the claim but can leave the card live.
    let view = history::standing(epoch, card).await?;
    if view.lineage != lineage
        || !same(&view.line.card, card)
        || !matches!(
            view.detail.standing,
            StateView::JudgedView(_)
                | StateView::DoneView(_)
                | StateView::ForcedView(_)
                | StateView::CancelledView(_)
        )
    {
        return Ok(());
    }

    // Check the clone after the network read, immediately before changing it.
    for parent in [&dir, &target, &cm] {
        if !metadata(parent)?.is_some_and(|entry| entry.is_dir()) {
            return Ok(());
        }
    }
    let claim = ClaimFile::held(&dir, launch)?;
    if claim.epoch != *epoch || !same(claim.lane.as_str(), lane) || !same(&claim.card, card) {
        return Ok(());
    }

    // Record the source outside the clone before moving it. A rename preserves
    // its device and inode even if the loop stops partway through removal.
    let record = setup::state_dir(epoch)?.join(format!("{launch}.old-debug"));
    if let Some(entry) = metadata(&old)? {
        let recorded = setup::read::<(u64, u64)>(&record)?.map(|(_, identity)| identity);
        if recorded != Some((entry.dev(), entry.ino())) {
            return Err(Error::Input(format!(
                "leaving unrecognized {}",
                old.display()
            )));
        }
        remove(&old, &entry, &record)?;
    }
    if let Some(entry) = metadata(&debug)? {
        setup::write(&record, &(entry.dev(), entry.ino()))?;
        if let Err(error) = renameat_with(CWD, &debug, CWD, &old, RenameFlags::NOREPLACE) {
            if let Err(e) = fs::remove_file(&record) {
                tracing::info!("cm run: cannot remove {}: {e}", record.display());
            }
            return Err(Error::io(&debug, error.into()));
        }
        remove(&old, &entry, &record)?;
    }
    Ok(())
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, Error> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(Error::io(path, error)),
    }
}

fn remove(old: &Path, entry: &fs::Metadata, record: &Path) -> Result<(), Error> {
    if entry.is_dir() {
        fs::remove_dir_all(old)
    } else {
        fs::remove_file(old)
    }
    .map_err(|e| Error::io(old, e))?;
    fs::remove_file(record).map_err(|e| Error::io(record, e))
}
