//! Reclaim debug builds only after both the card and its worker have finished.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use super::{Interrupt, Lane, Pass, SHIP, history, log_path};
use crate::api::types::StateView;
use crate::error::Error;
use crate::id::{Id, same};
use crate::run::setup::lock_log;
use crate::worktree::ClaimFile;

impl Pass<'_> {
    pub(super) async fn clear_debug(
        &mut self,
        epoch: &Id,
        lineage: &str,
        claims: &history::History,
    ) {
        let Ok(config) = self.config else { return };
        for (lane, launch, card) in self.history.claimed_starts(claims) {
            let Some(settings) = config.runner.lane(lane) else {
                continue;
            };
            if same(lane, SHIP) {
                continue;
            }
            if let Err(error) =
                clear_clone(settings, epoch, lineage, lane, launch, card, self.interrupt).await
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
    settings: &Lane,
    epoch: &Id,
    lineage: &str,
    lane: &str,
    launch: &Id,
    card: &str,
    interrupt: &mut Interrupt,
) -> Result<(), Error> {
    let (Some(root), Some(logs)) = (settings.worktrees(), settings.logs()) else {
        return Ok(());
    };
    let dir = root.join(launch.as_str());
    let target = dir.join("target");
    let cm = dir.join(".cm");
    let debug = target.join("debug");
    let old = cm.join("old-debug");
    let pending = kind(&old)?;
    let build = kind(&debug)?;
    if pending.is_none() && build.is_none() {
        return Ok(());
    }
    let Some(_lock) = lock_log(&log_path(logs, launch))? else {
        return Ok(());
    };
    if interrupt.wait(Duration::ZERO).await {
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
        if !kind(parent)?.is_some_and(|entry| entry.is_dir()) {
            return Ok(());
        }
    }
    let claim = ClaimFile::held(&dir, launch)?;
    if claim.epoch != *epoch || !same(claim.lane.as_str(), lane) || !same(&claim.card, card) {
        return Ok(());
    }

    // Finish an interrupted removal before reusing its destination.
    if let Some(entry) = pending {
        remove(&old, entry)?;
    }
    if let Some(entry) = build {
        fs::rename(&debug, &old).map_err(|e| Error::io(&debug, e))?;
        remove(&old, entry)?;
    }
    Ok(())
}

fn kind(path: &Path) -> Result<Option<fs::FileType>, Error> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(Error::io(path, error)),
    }
}

fn remove(old: &Path, entry: fs::FileType) -> Result<(), Error> {
    if entry.is_dir() {
        fs::remove_dir_all(old)
    } else {
        fs::remove_file(old)
    }
    .map_err(|e| Error::io(old, e))
}
