//! A launch log guards both cleanup steps. Exit frees scratch space, but
//! only a terminal card can give up a retry source.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::adjudicate::{self, SessionKind};
use super::{Config, Interrupt, Pass, SHIP, history};
use crate::api::types::{Events, RoleView, StateView};
use crate::card_files::CardFiles;
use crate::error::Error;
use crate::git::{self, CleanError, PublicationSource};
use crate::id::{Id, same};
use crate::worktree::{self, ClaimFile};

/// A pass clears clones after its starts. Checking many against a slow origin must not hold up
/// the next pass's.
const BOUND: Duration = Duration::from_secs(30);

/// Only a debug build lets the slow-origin test shorten the sweep.
fn bound() -> Duration {
    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var("CM_TEST_SWEEP_SECONDS")
        && let Ok(seconds) = value.parse()
    {
        return Duration::from_secs(seconds);
    }
    BOUND
}

#[test]
fn a_sweep_defaults_to_thirty_seconds() {
    assert_eq!(bound(), Duration::from_secs(30));
}

enum Stage {
    /// One more scratch pass for the whole checkout, including all its children.
    RetryScratch,
    WaitingForCard,
    /// Deleted, or kept and reported. Either way it is left alone until the loop starts again.
    Finished,
}

/// Every clone's scratch goes before the first clone is deleted. Deleting asks origin, so a
/// backlog of finished clones would otherwise hold back the space that new exits leave.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Scratch,
    Delete,
}

/// What the loop remembers between passes.
#[derive(Default)]
pub(super) struct Progress {
    stages: BTreeMap<PathBuf, Stage>,
    /// Clones already visited in a round that ran out of time. The next pass starts with the others.
    visited: BTreeSet<(Step, PathBuf)>,
}

enum Owner<'a> {
    Worker { lane: &'a str, launch: &'a Id },
    Session(SessionKind),
}

struct Sweep<'a> {
    epoch: &'a Id,
    lineage: &'a str,
    config: &'a Config,
    // Only terminal cards supply a role. A forecast needs its registered file.
    finished: BTreeMap<String, Option<RoleView>>,
    interrupt: &'a mut Interrupt,
    progress: &'a mut Progress,
    began: Instant,
    step: Step,
}

impl Pass<'_> {
    pub(in crate::run) async fn clear_clones(&mut self, epoch: &Id, events: &Events) {
        let Ok(config) = self.config else { return };
        let claims = history::History::read(&events.entries);
        let mut sweep = Sweep {
            epoch,
            lineage: &events.lineage,
            config,
            finished: BTreeMap::new(),
            interrupt: self.interrupt,
            progress: self.cleanup,
            began: Instant::now(),
            step: Step::Scratch,
        };
        for step in [Step::Scratch, Step::Delete] {
            sweep.step = step;
            for (lane, launch, card) in self.history.claimed_starts(&claims) {
                if sweep.over() {
                    return;
                }
                let dir = config.folders.worktrees(lane).join(launch.as_str());
                if same(lane, SHIP) || sweep.skips(&dir) {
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
            }
            for kind in SessionKind::ALL {
                if sweep.over() {
                    return;
                }
                let stage = kind.stage();
                let sessions = match adjudicate::sessions(&config.folders, stage, epoch) {
                    Ok(sessions) => sessions,
                    Err(error) => {
                        tracing::info!("cm run: cannot find {stage} sessions: {error}");
                        continue;
                    }
                };
                for (dir, log, card) in sessions {
                    if sweep.over() {
                        return;
                    }
                    if let Err(error) = sweep.session(&dir, &log, &card, kind).await {
                        tracing::info!("cm run: keeping session {}: {error}", dir.display());
                    }
                }
            }
        }
        if !sweep.over() {
            sweep.progress.visited.clear();
        }
    }
}

impl Sweep<'_> {
    fn over(&self) -> bool {
        self.interrupt.stopped() || self.began.elapsed() >= bound()
    }

    fn skips(&self, dir: &Path) -> bool {
        let done = match self.progress.stages.get(dir) {
            Some(Stage::Finished) => true,
            Some(Stage::WaitingForCard) => self.step == Step::Scratch,
            // Scratch comes first: a clone it could not clear is not deleted either.
            None | Some(Stage::RetryScratch) => self.step == Step::Delete,
        };
        done || self.progress.visited.contains(&(self.step, dir.to_owned()))
    }

    async fn session(
        &mut self,
        dir: &Path,
        log: &Path,
        card: &str,
        kind: SessionKind,
    ) -> Result<(), Error> {
        if !is_dir(dir)? || !regular(log)? {
            return Ok(());
        }
        let Some(_lock) = super::super::setup::lock_log(log)? else {
            return Ok(());
        };
        // The preceptor owns the root checkout. Adjudicators own only clones below it.
        if matches!(kind, SessionKind::Preceptor) {
            self.visit(dir, card, Owner::Session(kind)).await;
            return Ok(());
        }
        if metadata(&dir.join(".git"))?.is_some() {
            return Ok(());
        }
        let mut todo = vec![dir.to_owned()];
        while let Some(parent) = todo.pop() {
            for child in directories(&parent)? {
                if self.over() {
                    return Ok(());
                }
                if child.ends_with(".cm") {
                    continue;
                }
                // Stop at the first checkout, including a linked worktree.
                if metadata(&child.join(".git"))?.is_some() {
                    self.visit(&child, card, Owner::Session(kind)).await;
                } else if self.step == Step::Scratch
                    && regular(&child.join("CACHEDIR.TAG"))?
                    && kept(&child)?.disposable_cache()
                {
                    fs::remove_dir_all(&child).map_err(|e| Error::io(&child, e))?;
                } else {
                    todo.push(child);
                }
            }
        }
        Ok(())
    }

    async fn visit(&mut self, dir: &Path, card: &str, owner: Owner<'_>) {
        if self.skips(dir) {
            return;
        }
        self.progress.visited.insert((self.step, dir.to_owned()));
        if let Err(error) = self.clear(dir, card, owner).await {
            let stages = &mut self.progress.stages;
            let error = match error {
                CleanError::Interrupted(error) if !stages.contains_key(dir) => {
                    // Stay visited until the other clones have had their turn.
                    stages.insert(dir.to_owned(), Stage::RetryScratch);
                    tracing::info!(
                        card,
                        "cm run: will retry cleaning {}: {error}",
                        dir.display()
                    );
                    return;
                }
                CleanError::Interrupted(error) | CleanError::Other(error) => error,
            };
            // A failed `Delete` may only have missed the card, and settles its
            // own stage once it has read it.
            if self.step == Step::Scratch {
                stages.insert(dir.to_owned(), Stage::Finished);
            }
            tracing::info!(card, "cm run: keeping {}: {error}", dir.display());
        }
    }

    async fn clear(&mut self, dir: &Path, card: &str, owner: Owner<'_>) -> Result<(), CleanError> {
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
        if self.step == Step::Scratch {
            let mut todo = vec![dir.to_owned()];
            let mut tracked = BTreeSet::new();
            while let Some(path) = todo.pop() {
                git::top(&path)?;
                let kept = kept(&path)?;
                if self.interrupt.wait(Duration::ZERO).await || !owned()? {
                    return Ok(());
                }
                git::clean_ignored(&path, &kept.checkouts, &kept.records, &kept.rules, &tracked)?;
                // Keep paths from every enclosing index, even across a checkout
                // that tracks none of them itself.
                let first = todo.len();
                for child in kept.checkouts {
                    if below_records(dir, &child)
                        && metadata(&child.join(".git"))?.is_some_and(|m| m.is_dir() || m.is_file())
                    {
                        todo.push(child);
                    }
                }
                tracked.extend(git::files_below(&path, "--cached", &todo[first..])?);
            }
            let stages = &mut self.progress.stages;
            stages.insert(dir.to_owned(), Stage::WaitingForCard);
            return Ok(());
        }
        let finished = match self.finished.entry(card.to_ascii_lowercase()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let view = history::standing(self.epoch, card).await?;
                let terminal = view.lineage == self.lineage
                    && same(&view.line.card, card)
                    && matches!(
                        view.detail.standing,
                        StateView::JudgedView(_)
                            | StateView::DoneView(_)
                            | StateView::ForcedView(_)
                            | StateView::CancelledView(_)
                    );
                entry.insert(terminal.then_some(view.detail.role))
            }
        };
        let Some(role) = finished else { return Ok(()) };
        if self.interrupt.wait(Duration::ZERO).await || !owned()? {
            return Ok(());
        }
        // Report each retained clone once, even if origin cannot be reached.
        let stages = &mut self.progress.stages;
        stages.insert(dir.to_owned(), Stage::Finished);
        let source = match owner {
            Owner::Worker { .. } if ClaimFile::read(dir)?.direct => PublicationSource::Direct,
            Owner::Worker { .. } | Owner::Session(SessionKind::Adjudicator) => {
                PublicationSource::Origin
            }
            Owner::Session(SessionKind::Preceptor) => {
                let RoleView::WorkView(work) = role else {
                    return Err(Error::Input("forecast has no registered work card".into()).into());
                };
                let card = card.parse().map_err(Error::Input)?;
                let files = CardFiles::beside(&self.config.lanes)?;
                let (repo, _) = files.registered(self.epoch, &card, &work.file)?;
                PublicationSource::Registered {
                    root: files.root,
                    url: self.config.origins.of(&repo),
                }
            }
        };
        let paths = checkouts(dir)?;
        let mut locks = Vec::new();
        for path in &paths {
            if path != dir {
                locks.push((path, worktree::lock_pending(path)?));
            }
        }
        let mut proofs = Vec::new();
        for path in &paths {
            if self.interrupt.wait(Duration::ZERO).await || !owned()? {
                return Ok(());
            }
            git::top(path)?;
            let from = if path == dir {
                &source
            } else {
                &PublicationSource::Origin
            };
            proofs.push(worktree::disposable(path, from)?);
        }
        // No checkout goes until all are still the ones we checked and all are clean.
        if self.interrupt.wait(Duration::ZERO).await || !owned()? {
            return Ok(());
        }
        if checkouts(dir)? != paths {
            return Err(Error::Input("nested checkouts changed".into()).into());
        }
        for (path, lock) in &locks {
            let current = path.symlink_metadata().map_err(|e| Error::io(path, e))?;
            worktree::check_locked(path, lock, current)?;
        }
        for (path, proof) in paths.iter().zip(proofs) {
            worktree::check_changes(path)?;
            proof.check(path)?;
        }
        if owned()? && !self.interrupt.wait(Duration::ZERO).await {
            for path in paths.iter().rev() {
                remove_clone(path)?;
            }
        }
        Ok(())
    }
}

fn below_records(dir: &Path, path: &Path) -> bool {
    let records = dir.join(".cm");
    path != records && path.starts_with(records)
}

fn checkouts(dir: &Path) -> Result<BTreeSet<PathBuf>, Error> {
    let mut paths = BTreeSet::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(path) = todo.pop() {
        if !is_dir(&path.join(".git"))? || metadata(&path.join(".git/worktrees"))?.is_some() {
            return Err(Error::Input("linked worktree".into()));
        }
        // remove_clone spares only its own .cm. A previous pass may have
        // removed a nested checkout already, leaving just its records.
        let mut kept = kept(&path)?;
        let safe = path.join(".cm");
        // Published source can also live in a .cm directory. check_changes
        // and the origin checks cover all tracked files there.
        kept.records.retain(|dir| !dir.starts_with(&safe));
        if let Some(records) = git::files_below(&path, "--others", &kept.records)?.first() {
            return Err(Error::Input(format!(
                "removing {} would erase records in {}",
                path.display(),
                records.display()
            )));
        }
        for child in kept.checkouts {
            if !below_records(&path, &child) {
                return Err(Error::Input("nested checkout outside .cm".into()));
            }
            todo.push(child);
        }
        paths.insert(path);
    }
    Ok(paths)
}

/// What clearing must leave, below a clone's top.
#[derive(Default)]
struct Kept {
    checkouts: Vec<PathBuf>,
    /// Folders that hold a `.gitignore`.
    rules: Vec<PathBuf>,
    records: Vec<PathBuf>,
}

impl Kept {
    fn disposable_cache(&self) -> bool {
        self.checkouts.is_empty() && self.records.is_empty()
    }
}

// Never descend into a nested checkout, including a worktree with a .git file.
// Look up both names so that the filesystem determines case sensitivity.
fn kept(dir: &Path) -> Result<Kept, Error> {
    let mut found = Kept::default();
    let mut todo = vec![dir.to_owned()];
    while let Some(parent) = todo.pop() {
        for child in directories(&parent)? {
            if child.ends_with(".cm") {
                found.records.push(child.clone());
            }
            if metadata(&child.join(".git"))?.is_some() {
                found.checkouts.push(child);
            } else {
                if metadata(&child.join(".gitignore"))?.is_some() {
                    found.rules.push(child.clone());
                }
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
