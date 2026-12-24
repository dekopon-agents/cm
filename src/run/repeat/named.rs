//! A named loop owns the epoch between passes as well as during them.
//! Workers keep their own log locks and can outlive either kind of loop.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::Path;

use super::release::Version;
use super::{Config, LaneFault, Model, SHIP};
use crate::api::{
    self,
    types::{CardLine, LaneDemand, StateView, StateWord},
};
use crate::error::Error;
use crate::id::{Id, same};
use crate::plan::call;

const NAMED_CLAIMS: Version = Version::new(0, 2, 11);

pub(super) fn lock_file(dir: &Path, name: &str) -> Result<File, Error> {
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

pub(super) fn hold_pass(dir: &Path, name: &str) -> Result<Option<File>, Error> {
    let file = lock_file(dir, name)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(Error::io(&dir.join(name), error)),
    }
}

const OWNER: &str = "named.lock";
const PASSES: &str = "passes.lock";

// Reserve the named run first, so a second one is refused even while we
// wait for a standing pass already recording starts to finish.
async fn hold(dir: &Path, epoch: &Id, cards: &[Id]) -> Result<(File, File), Error> {
    let path = dir.join(OWNER);
    let Some(mut owner) = hold_pass(dir, OWNER)? else {
        let holder = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        return Err(Error::Input(format!(
            "named run for {epoch} already held by {holder}"
        )));
    };
    let holder = format!("pid {} for {}", std::process::id(), names(cards));
    owner
        .write_all(holder.as_bytes())
        .and_then(|()| owner.set_len(holder.len() as u64))
        .map_err(|e| Error::io(&path, e))?;
    let passes = lock_file(dir, PASSES)?;
    passes.lock().map_err(|e| Error::io(&dir.join(PASSES), e))?;
    let health = call!(api::client(None)?, get_health)?;
    if Version::parse(&health.version) < Some(NAMED_CLAIMS) {
        return Err(Error::Input(format!(
            "cm run --card needs cm-api {NAMED_CLAIMS} or newer for named claims (found {})",
            health.version
        )));
    }
    Ok((passes, owner))
}

pub(super) fn standing_pass(dir: &Path) -> Result<Option<File>, Error> {
    let file = lock_file(dir, PASSES)?;
    match file.try_lock_shared() {
        Ok(()) => Ok(Some(file)),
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
    _hold: (File, File),
    roots: Vec<Id>,
    live: BTreeMap<String, String>,
    previous_limit: BTreeMap<String, String>,
    limited: bool,
    // A card's links are fixed at creation. Keep them across passes,
    // until a restore changes the epoch lineage.
    lineage: String,
    above: BTreeMap<String, Vec<String>>,
}

impl Scope {
    pub(super) async fn open(dir: &Path, epoch: &Id, roots: Vec<Id>) -> Result<Self, Error> {
        if roots.is_empty() {
            return Ok(Self::Standing);
        }
        Ok(Self::Named(Family {
            _hold: hold(dir, epoch, &roots).await?,
            roots,
            live: BTreeMap::new(),
            previous_limit: BTreeMap::new(),
            limited: false,
            lineage: String::new(),
            above: BTreeMap::new(),
        }))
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
        Ok(())
    }

    pub(super) fn blockers(
        &self,
        cards: &[CardLine],
        lanes: &[LaneDemand],
        faulted: &[LaneFault],
        config: &Config,
        blocked_ships: &BTreeMap<String, String>,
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
            } else if same(&line.lane, SHIP)
                && let Some(reason) = blocked_ships.get(&line.card.to_ascii_lowercase())
            {
                reasons.push(reason.clone());
            } else if let Some(reason) = unavailable(config, &line.lane) {
                reasons.push(format!("{} settings: {reason}", line.lane));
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
    if config.runner.lane(lane).is_none() {
        return Some(format!("missing [lanes.{lane}]"));
    }
    if same(lane, SHIP) {
        config
            .ship()
            .is_none()
            .then(|| "need logs and a checkout or repositories".into())
    } else {
        Model::lane(config, lane).err().map(|e| e.to_string())
    }
}
