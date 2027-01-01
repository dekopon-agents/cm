//! A launch log guards both cleanup steps. Exit frees scratch space, but
//! only a terminal card can give up a retry source.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;
use tokio::task::JoinHandle;

use super::super::setup::LogLock;
use super::adjudicate::{self, SessionKind};
use super::{Folders, History, Pass, SHIP, history};
use crate::api::types::{Events, Logged, Pin, RoleView, StateView, VerbWord};
use crate::card_files::CardFiles;
use crate::error::Error;
use crate::git::{self, CleanError, PublicationSource};
use crate::id::{Id, same};
use crate::worktree::{self, ClaimFile};

/// Checked between visits. A publication check can finish after the deadline.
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

#[derive(Deserialize, Serialize)]
enum Stage {
    /// One more scratch pass for the whole checkout, including all its children.
    RetryScratch,
    WaitingForCard,
    /// Deleted, or kept and reported. Either way it is left alone until the loop starts again.
    Finished,
}

/// Every clone's scratch goes before the first clone is deleted. Deleting asks origin, so a
/// backlog of finished clones would otherwise hold back the space that new exits leave.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
enum Step {
    Scratch,
    Delete,
}

impl Step {
    const ALL: [Self; 2] = [Self::Scratch, Self::Delete];
}

/// Only scheduling crosses a handover. The sweep rebuilds its candidates from
/// history and never takes a path, card or publication proof from this file.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Progress {
    stages: BTreeMap<PathBuf, Stage>,
    /// Clones already visited in a round that ran out of time. The next pass starts with the others.
    visited: BTreeSet<(Step, PathBuf)>,
}

impl Progress {
    fn skips(&self, step: Step, dir: &Path) -> bool {
        let done = match self.stages.get(dir) {
            Some(Stage::Finished) => true,
            Some(Stage::WaitingForCard) => step == Step::Scratch,
            // Scratch comes first: a clone it could not clear is not deleted either.
            None | Some(Stage::RetryScratch) => step == Step::Delete,
        };
        done || self.visited.contains(&(step, dir.to_owned()))
    }
}

// A start confirmed locally can precede one recovered from history, or follow it.
// Only the start events put both in the same order.
fn oldest_first(workers: &mut [(String, Id, String)], events: &[Logged]) {
    let starts: BTreeMap<_, _> = events
        .iter()
        .filter(|event| event.verb == VerbWord::Start)
        .filter_map(|event| Some((event.launch.as_ref()?.to_ascii_lowercase(), event.seq)))
        .collect();
    workers.sort_by_cached_key(|(_, launch, _)| {
        starts
            .get(&launch.as_str().to_ascii_lowercase())
            .copied()
            .unwrap_or(u64::MAX)
    });
}

enum Owner<'a> {
    Worker { lane: &'a str, launch: &'a Id },
    Session(SessionKind),
}

#[derive(Clone)]
struct Terminal {
    // A forecast needs its registered file to prove publication.
    file: Option<Pin>,
}

struct Sweep<'a> {
    epoch: &'a Id,
    lineage: &'a str,
    lanes: &'a Path,
    origins: &'a crate::origins::Origins,
    finished: BTreeMap<String, Option<Terminal>>,
    control: watch::Receiver<Control>,
    halt: &'a AtomicBool,
    progress: &'a mut Progress,
    began: Instant,
    step: Step,
}

pub(super) enum Control {
    Pass,
    Stop,
}

/// The loop hands the cursor to just one sweep. Always join before exit or exec.
pub(super) enum Cleaner {
    Idle(Progress),
    Running {
        task: JoinHandle<Progress>,
        control: watch::Sender<Control>,
    },
}

impl Default for Cleaner {
    fn default() -> Self {
        Self::Idle(Progress::default())
    }
}

impl Cleaner {
    const FILE: &str = "cleanup.json";

    pub(super) fn save(&self, home: &Path) -> bool {
        let Self::Idle(progress) = self else {
            return false;
        };
        match crate::setup::write(&home.join(Self::FILE), progress) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!("cm run: cannot pass on clone cleanup progress: {error}");
                false
            }
        }
    }

    pub(super) fn resume(home: &Path) -> Self {
        let path = home.join(Self::FILE);
        match crate::setup::read(&path) {
            Ok(Some((_, progress))) => Self::Idle(progress),
            Ok(None) => {
                tracing::warn!(
                    "cm run: missing clone cleanup progress at {}",
                    path.display()
                );
                Self::default()
            }
            Err(error) => {
                tracing::warn!("cm run: cannot resume clone cleanup: {error}");
                Self::default()
            }
        }
    }

    pub(super) fn next_pass(&self) {
        if let Self::Running { control, .. } = self {
            control.send_replace(Control::Pass);
        }
    }

    pub(super) async fn stop(&mut self) {
        if let Self::Running { task, control } = self {
            control.send_replace(Control::Stop);
            match task.await {
                Ok(progress) => *self = Self::Idle(progress),
                Err(error) => {
                    tracing::warn!("cm run: clone cleanup stopped: {error}");
                    *self = Self::default();
                }
            }
        }
    }
}

impl Pass<'_> {
    pub(in crate::run) async fn start_cleanup(&mut self, epoch: &Id, events: &Events) {
        let Ok(config) = self.config else {
            return;
        };
        if self.interrupt.draining() || self.interrupt.stopped() {
            return;
        }
        if let Cleaner::Running { task, .. } = self.cleanup {
            if !task.is_finished() {
                return;
            }
            self.cleanup.stop().await;
        }
        let Cleaner::Idle(progress) = self.cleanup else {
            return;
        };
        // Launch logs exclude live workers. This lock excludes another
        // standing loop's sweep while both loops can still make passes.
        let exclusive = crate::setup::state_dir(epoch)
            .and_then(|dir| super::named::hold_pass(&dir, "cleanup.lock"));
        let exclusive = match exclusive {
            Ok(Some(lock)) => lock,
            Ok(None) => return,
            Err(error) => {
                tracing::info!("cm run: cannot lock clone cleanup: {error}");
                return;
            }
        };
        let claims = history::History::read(&events.entries);
        let mut workers: Vec<_> = self
            .history
            .claimed_starts(&claims)
            .filter(|(lane, _, _)| !same(lane, SHIP))
            .map(|(lane, launch, card)| (lane.to_owned(), launch.clone(), card.to_owned()))
            .collect();
        oldest_first(&mut workers, &events.entries);
        let logs = match History::open(epoch) {
            Ok(logs) => logs,
            Err(error) => {
                tracing::info!("cm run: cannot locate launch logs: {error}");
                return;
            }
        };
        let mut progress = std::mem::take(progress);
        let epoch = epoch.clone();
        let lineage = events.lineage.clone();
        let folders = config.folders.clone();
        let lanes = config.lanes.clone();
        let origins = config.origins.clone();
        let lock = self.pass_lock.clone();
        let (control, receiver) = watch::channel(Control::Pass);
        let halt = self.interrupt.halt_background.clone();
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let span = tracing::Span::current();
        let context = opentelemetry::Context::current();
        let task = tokio::task::spawn_blocking(move || {
            let _logging = tracing::dispatcher::set_default(&dispatch);
            let _span = span.enter();
            let _context = context.attach();
            // A motorcade must wait for the sweep even after the pass ends.
            let _locks = (lock, exclusive);
            let mut sweep = Sweep {
                epoch: &epoch,
                lineage: &lineage,
                lanes: &lanes,
                origins: &origins,
                finished: BTreeMap::new(),
                control: receiver,
                halt: &halt,
                progress: &mut progress,
                began: Instant::now(),
                step: Step::Scratch,
            };
            tokio::runtime::Handle::current().block_on(sweep.run(&folders, &logs, &workers));
            progress
        });
        *self.cleanup = Cleaner::Running { task, control };
    }
}

impl Sweep<'_> {
    async fn run(&mut self, folders: &Folders, logs: &History, workers: &[(String, Id, String)]) {
        for step in Step::ALL {
            self.step = step;
            for (lane, launch, card) in workers {
                if self.over() {
                    return;
                }
                let dir = folders.worktrees(lane).join(launch.as_str());
                if self.progress.skips(step, &dir) {
                    continue;
                }
                let locks = match logs.lock_logs(lane, launch, LogLock::Shared) {
                    Ok(locks) => locks,
                    Err(error) => {
                        tracing::info!(%launch, "cm run: cannot lock launch logs: {error}");
                        continue;
                    }
                };
                if !locks.is_empty() {
                    self.visit(&dir, card, Owner::Worker { lane, launch }).await;
                }
            }
            for kind in SessionKind::ALL {
                if self.over() {
                    return;
                }
                let stage = kind.stage();
                let sessions = match adjudicate::sessions(folders, stage, self.epoch) {
                    Ok(sessions) => sessions,
                    Err(error) => {
                        tracing::info!("cm run: cannot find {stage} sessions: {error}");
                        continue;
                    }
                };
                for (dir, log, card) in sessions {
                    if self.over() {
                        return;
                    }
                    if let Err(error) = self.session(&dir, &log, &card, kind).await {
                        tracing::info!("cm run: keeping session {}: {error}", dir.display());
                    }
                }
            }
        }
        if !self.over() {
            self.progress.visited.clear();
        }
    }

    fn stopped(&self) -> bool {
        self.halt.load(Ordering::Relaxed) || matches!(*self.control.borrow(), Control::Stop)
    }

    fn over(&self) -> bool {
        self.stopped() || self.began.elapsed() >= bound()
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
        let Some(_lock) = LogLock::Shared.take(log)? else {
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
        if self.progress.skips(self.step, dir) {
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
        } else if self.stopped() {
            match self.step {
                Step::Scratch => {
                    // A stop before clean must not put this exit behind origin checks.
                    self.progress.visited.remove(&(self.step, dir.to_owned()));
                }
                Step::Delete => {
                    // The successor (or this loop if exec fails) must retry the group.
                    self.progress
                        .stages
                        .insert(dir.to_owned(), Stage::WaitingForCard);
                }
            }
        }
    }

    async fn terminal(&mut self, card: &str) -> Result<Option<Terminal>, Error> {
        if self.stopped() {
            return Ok(None);
        }
        // Share a card read within a pass, never across passes.
        if self.control.borrow_and_update().has_changed() {
            self.finished.clear();
        }
        let finished = match self.finished.entry(card.to_ascii_lowercase()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mut control = self.control.clone();
                let view = tokio::select! {
                    biased;
                    _ = control.wait_for(|signal| matches!(signal, Control::Stop)) => return Ok(None),
                    view = history::standing(self.epoch, card) => view?,
                };
                let terminal = view.lineage == self.lineage
                    && same(&view.line.card, card)
                    && matches!(
                        view.detail.standing,
                        StateView::JudgedView(_)
                            | StateView::DoneView(_)
                            | StateView::ForcedView(_)
                            | StateView::CancelledView(_)
                    );
                entry.insert(terminal.then_some(Terminal {
                    file: match view.detail.role {
                        RoleView::WorkView(work) => Some(work.file),
                        _ => None,
                    },
                }))
            }
        };
        Ok(finished.clone())
    }

    async fn clear(&mut self, dir: &Path, card: &str, owner: Owner<'_>) -> Result<(), CleanError> {
        if !is_dir(dir)? || !is_dir(&dir.join(".git"))? {
            return Ok(());
        }
        // A path can be reused while we wait for the API or origin.
        let lock = worktree::lock_pending(dir)?;
        let epoch = self.epoch;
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
            Ok(claim.epoch == *epoch
                && same(claim.lane.as_str(), lane)
                && same(&claim.card, card)
                && claim.card_kind != crate::api::types::CardKind::Ship)
        };
        if !owned()? || self.stopped() {
            return Ok(());
        }
        if self.step == Step::Scratch {
            let mut todo = vec![dir.to_owned()];
            let mut tracked = BTreeSet::new();
            while let Some(path) = todo.pop() {
                git::top(&path)?;
                let kept = kept(&path)?;
                if self.stopped() || !owned()? {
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
        let Some(terminal) = self.terminal(card).await? else {
            return Ok(());
        };
        if self.stopped() || !owned()? {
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
                let Some(file) = &terminal.file else {
                    return Err(Error::Input("forecast has no registered work card".into()).into());
                };
                let card = card.parse().map_err(Error::Input)?;
                let files = CardFiles::beside(self.lanes)?;
                let (repo, _) = files.registered(self.epoch, &card, file)?;
                PublicationSource::Registered {
                    root: files.root,
                    url: self.origins.of(&repo),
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
            if self.stopped() || !owned()? {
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
        // Origin may have kept us through a new pass, even a restore.
        if self.control.borrow().has_changed() {
            self.progress
                .stages
                .insert(dir.to_owned(), Stage::WaitingForCard);
            let Some(current) = self.terminal(card).await? else {
                return Ok(());
            };
            if matches!(owner, Owner::Session(SessionKind::Preceptor))
                && !matches!((&terminal.file, current.file), (Some(old), Some(new))
                    if old.reference == new.reference && old.hash == new.hash)
            {
                return Ok(());
            }
            self.progress.stages.insert(dir.to_owned(), Stage::Finished);
        }
        // No checkout goes until all are still the ones we checked and all are clean.
        if self.stopped() || !owned()? {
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
        // A further pass during the final checks invalidates the card read
        // again. Leave the whole proof for another sweep.
        if self.control.borrow().has_changed() {
            self.progress
                .stages
                .insert(dir.to_owned(), Stage::WaitingForCard);
        } else if owned()? && !self.stopped() {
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

#[test]
fn unreadable_handover_progress_starts_again_with_scratch() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join(Cleaner::FILE);
    for contents in [
        r#"{"stages":{"clone":"Finished"},"visited":[],"extra":1}"#,
        r#"{"stages":{"clone":"Finished"}"#,
    ] {
        fs::write(&path, contents).unwrap();
        let Cleaner::Idle(progress) = Cleaner::resume(home.path()) else {
            unreachable!()
        };
        assert!(!progress.skips(Step::Scratch, Path::new("clone")));
        assert!(progress.skips(Step::Delete, Path::new("clone")));
    }
    assert!(!Cleaner::default().save(&path));
}

#[test]
fn short_sweeps_reach_the_tail_across_handovers() {
    use serde_json::json;

    let home = tempfile::tempdir().unwrap();
    let mut workers = Vec::new();
    let mut starts = Vec::new();
    for i in 0..=1000 {
        let name = format!("worker-{i:04}");
        workers.push(("build".into(), name.parse().unwrap(), name.clone()));
        starts.push(
            serde_json::from_value(json!({
                "seq": 1001 - i, "at": 1, "actor": "run", "verb": "start",
                "lane": "build", "launch": name,
            }))
            .unwrap(),
        );
    }
    oldest_first(&mut workers, &starts);
    // The newest worker is still running through the first deletion sweep.
    let newest = workers.pop().unwrap();
    let mut progress = Progress::default();
    let mut cleaned = 0;
    let mut deletions = Vec::new();
    for round in 0..140 {
        if round == 34 {
            assert!(!deletions.is_empty());
            workers.push(newest.clone());
        }
        let mut seconds = 0;
        'sweep: for step in Step::ALL {
            for (_, launch, _) in &workers {
                let dir = Path::new(launch.as_str());
                if progress.skips(step, dir) {
                    continue;
                }
                progress.visited.insert((step, dir.to_owned()));
                match step {
                    Step::Scratch => {
                        cleaned += 1;
                        progress
                            .stages
                            .insert(dir.to_owned(), Stage::WaitingForCard);
                        seconds += 1;
                    }
                    Step::Delete => {
                        assert_eq!(cleaned, workers.len());
                        deletions.push(launch.to_string());
                        // Leave the oldest card open to exercise the round's visit set.
                        if deletions.len() > 1 {
                            progress.stages.insert(dir.to_owned(), Stage::Finished);
                        }
                        seconds += 3;
                    }
                }
                if Duration::from_secs(seconds) >= BOUND {
                    break 'sweep;
                }
            }
        }
        if deletions.len() == workers.len() {
            break;
        }
        assert!(Cleaner::Idle(progress).save(home.path()));
        let Cleaner::Idle(resumed) = Cleaner::resume(home.path()) else {
            unreachable!()
        };
        progress = resumed;
    }
    assert_eq!(
        deletions,
        (0..=1000)
            .rev()
            .map(|i| format!("worker-{i:04}"))
            .collect::<Vec<_>>()
    );
}
