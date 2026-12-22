//! A launch log guards both cleanup steps. Exit frees scratch space, but
//! only a terminal card can give up a retry source.

use std::collections::{BTreeMap, btree_map::Entry};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{Interrupt, Lane, Pass, SHIP, history};
use crate::api::types::StateView;
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::worktree::{self, ClaimFile};

pub(super) enum Stage {
    WaitingForCard,
    Finished,
}

enum Owner<'a> {
    Worker { lane: &'a str, launch: &'a Id },
    Session,
}

struct Sweep<'a> {
    epoch: &'a Id,
    lineage: &'a str,
    finished: BTreeMap<String, bool>,
    interrupt: &'a mut Interrupt,
    clean: &'a mut BTreeMap<PathBuf, Stage>,
}

impl Pass<'_> {
    pub(super) async fn clear_clones(
        &mut self,
        epoch: &Id,
        lineage: &str,
        claims: &history::History,
    ) {
        let Ok(config) = self.config else { return };
        let mut sweep = Sweep {
            epoch,
            lineage,
            finished: BTreeMap::new(),
            interrupt: self.interrupt,
            clean: self.clean,
        };
        for (lane, launch, card) in self.history.claimed_starts(claims) {
            let Some(root) = config.runner.lane(lane).and_then(Lane::worktrees) else {
                continue;
            };
            let dir = root.join(launch.as_str());
            if same(lane, SHIP) || matches!(sweep.clean.get(&dir), Some(Stage::Finished)) {
                continue;
            }
            let locks = match self.history.lock_logs(lane, launch) {
                Ok(locks) => locks,
                Err(error) => {
                    tracing::info!(%launch, "cm run: cannot lock launch logs: {error}");
                    continue;
                }
            };
            if !locks.is_empty() {
                sweep
                    .visit(&dir, card, Owner::Worker { lane, launch })
                    .await;
            }
            if matches!(sweep.interrupt, Interrupt::Stopped) {
                return;
            }
        }
        let Some(table) = &config.runner.adjudicate else {
            return;
        };
        let sessions = match table.sessions(epoch) {
            Ok(sessions) => sessions,
            Err(error) => {
                tracing::info!("cm run: cannot find adjudicator sessions: {error}");
                return;
            }
        };
        for (dir, log, card) in sessions {
            if let Err(error) = sweep.session(&dir, &log, &card).await {
                tracing::info!("cm run: keeping session {}: {error}", dir.display());
            }
            if matches!(sweep.interrupt, Interrupt::Stopped) {
                break;
            }
        }
    }
}

impl Sweep<'_> {
    async fn session(&mut self, dir: &Path, log: &Path, card: &str) -> Result<(), Error> {
        if !is_dir(dir)? || !regular(log)? || metadata(&dir.join(".git"))?.is_some() {
            return Ok(());
        }
        let Some(_lock) = super::super::setup::lock_log(log)? else {
            return Ok(());
        };
        let mut todo = vec![dir.to_owned()];
        while let Some(parent) = todo.pop() {
            for child in directories(&parent)? {
                if child.ends_with(".cm") {
                    continue;
                }
                // Stop at the first checkout, including a linked worktree.
                if metadata(&child.join(".git"))?.is_some() {
                    self.visit(&child, card, Owner::Session).await;
                    if matches!(self.interrupt, Interrupt::Stopped) {
                        return Ok(());
                    }
                } else {
                    todo.push(child);
                }
            }
        }
        Ok(())
    }

    async fn visit(&mut self, dir: &Path, card: &str, owner: Owner<'_>) {
        if matches!(self.clean.get(dir), Some(Stage::Finished)) {
            return;
        }
        if let Err(error) = self.clear(dir, card, owner).await {
            tracing::info!(card, "cm run: keeping {}: {error}", dir.display());
        }
    }

    async fn clear(&mut self, dir: &Path, card: &str, owner: Owner<'_>) -> Result<(), Error> {
        if !is_dir(dir)? || !is_dir(&dir.join(".git"))? {
            return Ok(());
        }
        // A path can be reused while we wait for the API or origin.
        let lock = worktree::lock_pending(dir)?;
        let owned = || -> Result<bool, Error> {
            let current = dir.symlink_metadata().map_err(|e| Error::io(dir, e))?;
            worktree::check_locked(dir, &lock, current)?;
            if !is_dir(&dir.join(".git"))? {
                return Ok(false);
            }
            let Owner::Worker { lane, launch } = owner else {
                return Ok(true);
            };
            if !is_dir(&dir.join(".cm"))? || !regular(&dir.join(worktree::CLAIM))? {
                return Ok(false);
            }
            let claim = ClaimFile::held(dir, launch)?;
            Ok(claim.epoch == *self.epoch
                && same(claim.lane.as_str(), lane)
                && same(&claim.card, card)
                && claim.card_kind != crate::api::types::CardKind::Ship)
        };
        if !owned()? || self.interrupt.wait(Duration::ZERO).await {
            return Ok(());
        }
        if !self.clean.contains_key(dir) {
            git::top(dir)?;
            // One -f protects checkouts Git recognizes. A broken .git file
            // would not get that protection, so check before cleaning too.
            nested(dir)?;
            if self.interrupt.wait(Duration::ZERO).await || !owned()? {
                return Ok(());
            }
            git::git(dir, &["clean", "-dfqX", "-e", "!/.cm/", "-e", "!/.cm/*"])?;
            self.clean.insert(dir.to_owned(), Stage::WaitingForCard);
        }
        let finished = match self.finished.entry(card.to_ascii_lowercase()) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let view = history::standing(self.epoch, card).await?;
                *entry.insert(
                    view.lineage == self.lineage
                        && same(&view.line.card, card)
                        && matches!(
                            view.detail.standing,
                            StateView::JudgedView(_)
                                | StateView::DoneView(_)
                                | StateView::ForcedView(_)
                                | StateView::CancelledView(_)
                        ),
                )
            }
        };
        if !finished || self.interrupt.wait(Duration::ZERO).await || !owned()? {
            return Ok(());
        }
        // Report each retained clone once, even if origin cannot be reached.
        self.clean.insert(dir.to_owned(), Stage::Finished);
        git::top(dir)?;
        worktree::disposable(dir)?;
        // Recheck after the network round trip, still holding the launch log.
        if self.interrupt.wait(Duration::ZERO).await || !owned()? {
            return Ok(());
        }
        if nested(dir)? || metadata(&dir.join(".git/worktrees"))?.is_some() {
            return Err(Error::Input("nested checkout or linked worktree".into()));
        }
        worktree::check_changes(dir)?;
        if owned()? && !self.interrupt.wait(Duration::ZERO).await {
            remove_clone(dir)?;
        }
        Ok(())
    }
}

// Never descend into a nested checkout, including a worktree with a .git file.
// Look up .git by name so that the filesystem determines case sensitivity.
fn nested(dir: &Path) -> Result<bool, Error> {
    let mut found = false;
    let mut todo = vec![dir.to_owned()];
    while let Some(parent) = todo.pop() {
        for child in directories(&parent)? {
            if metadata(&child.join(".git"))?.is_some() {
                git::bytes(&child, &["rev-parse", "--resolve-git-dir", ".git"])?;
                found = true;
            } else {
                todo.push(child);
            }
        }
    }
    Ok(found)
}

fn directories(parent: &Path) -> Result<Vec<PathBuf>, Error> {
    let io = |error| Error::io(parent, error);
    let mut dirs = Vec::new();
    for entry in fs::read_dir(parent).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.file_type().map_err(io)?.is_dir() && entry.file_name() != ".git" {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

fn remove_clone(dir: &Path) -> Result<(), Error> {
    let io = |error| Error::io(dir, error);
    let mut records = false;
    for entry in fs::read_dir(dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.file_name() == ".cm" {
            records = true;
        } else if entry.file_type().map_err(io)?.is_dir() {
            fs::remove_dir_all(entry.path()).map_err(io)?;
        } else {
            fs::remove_file(entry.path()).map_err(io)?;
        }
    }
    if !records {
        fs::remove_dir(dir).map_err(io)?;
    }
    Ok(())
}

fn regular(path: &Path) -> Result<bool, Error> {
    Ok(metadata(path)?.is_some_and(|m| m.is_file()))
}

fn is_dir(path: &Path) -> Result<bool, Error> {
    Ok(metadata(path)?.is_some_and(|m| m.is_dir()))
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
