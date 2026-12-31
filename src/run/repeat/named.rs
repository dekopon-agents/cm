//! A named loop owns the epoch between passes as well as during them.
//! Workers keep their own log locks and can outlive either kind of loop.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use super::release::Version;
use super::{Config, Hourly, LaneFault, Model, SHIP};
use crate::api::{
    self,
    types::{CardLine, LaneDemand, StateView, StateWord},
};
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::id::{Id, same};
use crate::plan::call;

const NAMED_CLAIMS: Version = Version::new(0, 2, 11);

pub(in crate::run) fn lock_file(dir: &Path, name: &str) -> Result<File, Error> {
    fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let path = dir.join(name);
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(|e| Error::io(&path, e))
}

pub(super) fn hold_pass(dir: &Path, name: &str) -> Result<Option<FileLock>, Error> {
    let file = lock_file(dir, name)?;
    match FileLock::try_lock(file) {
        Ok(lock) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(Error::io(&dir.join(name), error)),
    }
}

const OWNER: &str = "named.lock";
const PASSES: &str = "passes.lock";

/// Who holds the epoch, as the holder wrote it; none before any motorcade ran.
fn holder(dir: &Path) -> Result<Option<String>, Error> {
    let path = dir.join(OWNER);
    match fs::read_to_string(&path) {
        Ok(holder) => Ok(Some(holder)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(&path, e)),
    }
}

/// How often a waiting loop says in its status file that it waits.
const SAY: Duration = Duration::from_secs(60);

/// A standing loop's wait for a motorcade to end.
#[derive(Default)]
pub(super) struct Waiting {
    /// The holder last logged. Another motorcade can take the epoch between two looks.
    logged: Option<Option<String>>,
    said: Option<Instant>,
}

impl Waiting {
    /// Logs each holder once and calls `say` each minute, waiting on if that fails. Returns how
    /// long until the next call.
    pub(super) fn look(
        &mut self,
        dir: &Path,
        epoch: &Id,
        say: impl FnOnce() -> Result<(), Error>,
    ) -> Result<Duration, Error> {
        let held = holder(dir)?;
        if self.logged.as_ref() != Some(&held) {
            let by = held.as_deref().map(|by| format!(": {by}"));
            tracing::info!(
                "cm run: holding starts while a named run holds {epoch}{}",
                by.unwrap_or_default()
            );
            self.logged = Some(held);
        }
        let since = self.said.map(|said| said.elapsed());
        if let Some(left) = since.and_then(|since| SAY.checked_sub(since))
            && !left.is_zero()
        {
            return Ok(left);
        }
        if let Err(error) = say() {
            tracing::info!("cm run: the status file does not say this loop waits: {error}");
        }
        self.said = Some(Instant::now());
        Ok(SAY)
    }
}

// Reserve the named run first, so a second one is refused even while we
// wait for a standing pass already recording starts to finish.
async fn hold(
    dir: &Path,
    epoch: &Id,
    cards: &[Id],
    word: &str,
) -> Result<(FileLock, FileLock), Error> {
    let path = dir.join(OWNER);
    let Some(owner) = hold_pass(dir, OWNER)? else {
        let by = holder(dir)?.unwrap_or_else(|| "another process".to_owned());
        return Err(Error::Input(format!(
            "named run for {epoch} already held by {by}. Run this again once that one has ended"
        )));
    };
    let by = format!(
        "the motorcade pid {} for {}, called with \"{word}\"",
        std::process::id(),
        names(cards)
    );
    owner
        .file()
        .write_all(by.as_bytes())
        .and_then(|()| owner.file().set_len(by.len() as u64))
        .map_err(|e| Error::io(&path, e))?;
    let passes = lock_file(dir, PASSES)?;
    let passes = FileLock::lock(passes).map_err(|e| Error::io(&dir.join(PASSES), e))?;
    let health = call!(api::client(None)?, get_health)?;
    if Version::parse(&health.version) < Some(NAMED_CLAIMS) {
        return Err(Error::Input(format!(
            "cm motorcade needs cm-api {NAMED_CLAIMS} or newer for named claims (found {})",
            health.version
        )));
    }
    Ok((passes, owner))
}

/// A motorcade may already be waiting for our round's shared pass lock.
/// Let it take the epoch before beginning any more work.
pub(super) fn reserved(dir: &Path) -> Result<bool, Error> {
    let path = dir.join(OWNER);
    let file = match File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(Error::io(&path, e)),
    };
    match FileLock::try_lock_shared(file) {
        Ok(_) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(Error::io(&path, e)),
    }
}

pub(super) fn standing_pass(dir: &Path) -> Result<Option<FileLock>, Error> {
    if reserved(dir)? {
        return Ok(None);
    }
    let file = lock_file(dir, PASSES)?;
    match FileLock::try_lock_shared(file) {
        Ok(lock) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(Error::io(&dir.join(PASSES), e)),
    }
}

pub(super) enum Scope {
    Standing,
    Named(Family),
    Finished,
}

pub(super) struct Family {
    _hold: (FileLock, FileLock),
    roots: Vec<Id>,
    /// Every card under the roots that the last whole read found live, as the board names it.
    /// None before one.
    left: Option<Vec<String>>,
    live: BTreeMap<String, String>,
    previous_limit: BTreeMap<String, String>,
    limited: bool,
    // A card's links are fixed at creation. Keep them across passes,
    // until a restore changes the epoch lineage.
    lineage: String,
    above: BTreeMap<String, Vec<String>>,
}

impl Scope {
    pub(super) async fn motorcade(
        dir: &Path,
        epoch: &Id,
        roots: Vec<Id>,
        word: &str,
    ) -> Result<Self, Error> {
        let hold = hold(dir, epoch, &roots, word).await?;
        tracing::info!(
            "cm run: motorcade for {}, called with \"{word}\"",
            names(&roots)
        );
        Ok(Self::Named(Family {
            _hold: hold,
            roots,
            left: None,
            live: BTreeMap::new(),
            previous_limit: BTreeMap::new(),
            limited: false,
            lineage: String::new(),
            above: BTreeMap::new(),
        }))
    }

    /// The last lines of a loop whose drain is over.
    pub(super) fn drained(&self) {
        tracing::info!("cm run: drained: nothing this loop started is still running");
        let Self::Named(family) = self else { return };
        let roots = names(&family.roots);
        match family.left.as_deref() {
            Some([]) => tracing::info!("cm run: nothing live under {roots}"),
            Some(left) => tracing::info!("cm run: left unfinished: {}", left.join(", ")),
            None => tracing::info!("cm run: left unfinished: {roots}, with no pass of their own"),
        }
    }

    pub(super) fn includes(&self, card: &str) -> bool {
        match self {
            Self::Standing => true,
            Self::Named(family) => family.includes(card),
            Self::Finished => false,
        }
    }
}

fn names(cards: &[Id]) -> String {
    cards.iter().map(Id::as_str).collect::<Vec<_>>().join(", ")
}

fn links(line: &CardLine) -> Vec<String> {
    line.subject
        .iter()
        .chain(&line.parent)
        .map(|id| id.to_ascii_lowercase())
        .collect()
}

impl Family {
    // Take the last pass's result before any reads so even a failed pass
    // breaks the streak.
    pub(super) fn begin_pass(&mut self) {
        self.previous_limit.clear();
        if std::mem::take(&mut self.limited) {
            std::mem::swap(&mut self.previous_limit, &mut self.live);
        }
    }

    pub(super) fn includes(&self, card: &str) -> bool {
        self.live.contains_key(&card.to_ascii_lowercase())
    }

    pub(super) fn on_lane(&self, card: &str, lane: &str) -> bool {
        self.live
            .get(&card.to_ascii_lowercase())
            .is_some_and(|current| same(current, lane))
    }

    pub(super) async fn validate(&self, epoch: &Id) -> Result<(), Error> {
        for card in &self.roots {
            super::history::standing(epoch, card.as_str())
                .await
                .map_err(|error| Error::Input(format!("--card {card}: {error}")))?;
        }
        Ok(())
    }

    /// A replacement can outlive both the bug it was created under and
    /// the bug's subject. Read missing links once, even on a cold start.
    pub(super) async fn select(
        &mut self,
        epoch: &Id,
        lineage: &str,
        cards: &[CardLine],
    ) -> Result<(), Error> {
        if self.lineage != lineage {
            self.lineage = lineage.to_owned();
            self.above.clear();
            self.previous_limit.clear();
        }
        for line in cards {
            self.above
                .insert(line.card.to_ascii_lowercase(), links(line));
        }
        let roots: BTreeSet<_> = self
            .roots
            .iter()
            .map(|id| id.as_str().to_ascii_lowercase())
            .collect();
        self.live.clear();
        for line in cards {
            let mut pending = vec![line.card.to_ascii_lowercase()];
            let mut seen = BTreeSet::new();
            while let Some(id) = pending.pop() {
                if roots.contains(&id) {
                    self.live.insert(
                        line.card.to_ascii_lowercase(),
                        line.lane.to_ascii_lowercase(),
                    );
                    break;
                }
                if !seen.insert(id.clone()) {
                    continue;
                }
                let parents = match self.above.entry(id) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => {
                        let view = super::history::standing(epoch, entry.key()).await?;
                        if view.lineage != lineage {
                            return Err(Error::Input(
                                "the epoch lineage changed while reading card ancestry".into(),
                            ));
                        }
                        entry.insert(links(&view.line))
                    }
                };
                pending.extend(parents.iter().cloned());
            }
        }
        let left = cards.iter().filter(|line| self.includes(&line.card));
        self.left = Some(left.map(|line| line.card.clone()).collect());
        Ok(())
    }

    pub(super) fn blockers(
        &self,
        cards: &[CardLine],
        lanes: &[LaneDemand],
        faulted: &[LaneFault],
        config: &Config,
    ) -> BTreeMap<String, String> {
        let mut blocked = BTreeMap::new();
        for line in cards.iter().filter(|line| self.includes(&line.card)) {
            let mut reasons = Vec::new();
            if lanes
                .iter()
                .any(|lane| same(&lane.lane, &line.lane) && lane.capacity_left.is_none())
            {
                reasons.push(format!("needs a person on {}", line.lane));
            } else if let Some(fault) = faulted.iter().find(|f| same(&f.lane, &line.lane)) {
                reasons.push(format!("{} paused: {}", line.lane, fault.reason));
                for bug in cards.iter().filter(|c| {
                    c.subject_lane
                        .as_deref()
                        .is_some_and(|lane| same(lane, &line.lane))
                }) {
                    reasons.push(format!("lane fault {}", bug.card));
                }
            } else if let Some(reason) = unavailable(config, &line.lane) {
                reasons.push(format!("{} settings: {reason}", line.lane));
            }
            for wait in &line.outside {
                if !wait.met
                    && let Some(pull) = &wait.pull
                {
                    reasons.push(format!("needs the maintainer to merge {pull}"));
                }
            }
            for wait in &line.waits_on {
                if !self.includes(&wait.card) {
                    reasons.push(format!("waits on {} outside the set", wait.card));
                }
            }
            if !reasons.is_empty() {
                blocked.insert(line.card.to_ascii_lowercase(), reasons.join(", "));
            }
        }
        blocked
    }

    pub(super) async fn finished(
        &mut self,
        epoch: &Id,
        cards: &[CardLine],
        blocked: &mut BTreeMap<String, String>,
        for_limit: bool,
    ) -> bool {
        if self.live.is_empty() {
            tracing::info!("cm run: nothing live under {}", names(&self.roots));
            return true;
        }
        let selected: Vec<_> = cards
            .iter()
            .filter(|line| self.includes(&line.card))
            .collect();
        // A submitted subject can itself be waiting on a blocked gate. Propagate
        // only proven blockers. A full lane or an unread gauge can recover.
        while blocked.len() < selected.len() {
            let before = blocked.len();
            for line in &selected {
                if let Some(wait) = line
                    .waits_on
                    .iter()
                    .find(|w| blocked.contains_key(&w.card.to_ascii_lowercase()))
                {
                    blocked
                        .entry(line.card.to_ascii_lowercase())
                        .or_insert_with(|| format!("waits on {}", wait.card));
                }
            }
            if blocked.len() == before {
                return false;
            }
        }
        // Working survives a cut or expiry. Only check leases when all
        // remaining cards would otherwise end the run.
        for line in selected
            .iter()
            .filter(|line| line.state == StateWord::Working)
        {
            let view = match super::history::standing(epoch, &line.card).await {
                Ok(view) if view.lineage == self.lineage => view,
                Ok(_) => return false,
                Err(error) => {
                    tracing::info!("cm run: cannot check the lease of {}: {error}", line.card);
                    return false;
                }
            };
            let StateView::ClaimView(claim) = view.detail.standing else {
                // The board changed during the read. Recheck it next pass.
                return false;
            };
            if !claim.cut
                && claim
                    .lease_until
                    .is_some_and(|end| end > crate::tokens::now())
            {
                return false;
            }
        }
        if for_limit && self.previous_limit.keys().ne(self.live.keys()) {
            self.limited = true;
            return false;
        }
        for line in selected {
            tracing::info!(
                "cm run: {} {}",
                line.card,
                blocked[&line.card.to_ascii_lowercase()]
            );
        }
        true
    }
}

// Use the same prerequisites as a start.
fn unavailable(config: &Config, lane: &str) -> Option<String> {
    if let Some(unrun) = super::unrun_script(&config.table, lane) {
        return Some(unrun.to_string());
    }
    if let Ok(Hourly::Paused(why)) = config.runner.ceiling(lane) {
        return Some(why);
    }
    let unready = match same(lane, SHIP) {
        true => config.ship().err(),
        false => Model::lane(config, lane).err(),
    };
    unready.map(|error| error.to_string())
}
