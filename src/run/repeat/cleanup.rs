//! Reclaim debug builds only after both the card and its worker have finished.

use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use super::{History, Interrupt, Lane, Pass, SHIP, history};
use crate::api::types::StateView;
use crate::error::Error;
use crate::id::{Id, same};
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
    let Some(entry) = metadata(&debug)? else {
        return Ok(());
    };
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

    if entry.is_dir() {
        fs::remove_dir_all(&debug)
    } else {
        fs::remove_file(&debug)
    }
    .map_err(|error| Error::io(&debug, error))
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
