//! A named loop owns the epoch between passes as well as during them.
//! Workers keep their own log locks and can outlive either kind of loop.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::Path;

use super::release::Version;
use crate::api::{
    self,
    types::{CardLine, LaneDemand, StateWord},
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
pub(super) async fn hold(dir: &Path, epoch: &Id, cards: &[Id]) -> Result<(File, File), Error> {
    let path = dir.join(OWNER);
    let Some(mut owner) = hold_pass(dir, OWNER)? else {
        let holder = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        return Err(Error::Input(format!(
            "named run for {epoch} already held by {holder}"
        )));
    };
    let names = cards.iter().map(Id::as_str).collect::<Vec<_>>().join(", ");
    let holder = format!("pid {} for {names}", std::process::id());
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
    Named {
        roots: Vec<Id>,
        live: BTreeSet<String>,
    },
    Finished,
}

impl Scope {
    pub(super) fn includes(&self, card: &str) -> bool {
        match self {
            Self::Standing => true,
            Self::Named { live, .. } => live.contains(&card.to_ascii_lowercase()),
            Self::Finished => false,
        }
    }

    pub(super) fn observe(&mut self, cards: &[CardLine], lanes: &[LaneDemand]) {
        let Self::Named { roots, live } = self else {
            return;
        };
        // Seed even absent roots. A shipped subject can still have live children.
        let mut under: BTreeSet<_> = roots
            .iter()
            .map(|id| id.as_str().to_ascii_lowercase())
            .collect();
        loop {
            let before = under.len();
            for line in cards {
                if line
                    .subject
                    .iter()
                    .chain(&line.parent)
                    .any(|id| under.contains(&id.to_ascii_lowercase()))
                {
                    under.insert(line.card.to_ascii_lowercase());
                }
            }
            if before == under.len() {
                break;
            }
        }
        let selected: Vec<_> = cards
            .iter()
            .filter(|line| under.contains(&line.card.to_ascii_lowercase()))
            .collect();
        *live = selected
            .iter()
            .map(|line| line.card.to_ascii_lowercase())
            .collect();
        if selected.is_empty() {
            let names = roots.iter().map(Id::as_str).collect::<Vec<_>>().join(", ");
            tracing::info!("cm run: nothing live under {names}");
            *self = Self::Finished;
            return;
        }

        // A submitted subject can itself be waiting on a blocked gate. Propagate
        // only proven blockers. A full lane or an unread gauge can recover.
        let mut blocked = BTreeMap::new();
        for line in &selected {
            if line.state == StateWord::Working {
                return;
            }
            let mut reasons = Vec::new();
            if lanes
                .iter()
                .any(|lane| same(&lane.lane, &line.lane) && lane.capacity_left.is_none())
            {
                reasons.push(format!("needs a person on {}", line.lane));
            }
            for wait in &line.waits_on {
                if !under.contains(&wait.card.to_ascii_lowercase()) {
                    reasons.push(format!("waits on {} outside the set", wait.card));
                }
            }
            if !reasons.is_empty() {
                blocked.insert(line.card.to_ascii_lowercase(), reasons.join(", "));
            }
        }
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
                return;
            }
        }
        for line in selected {
            tracing::info!(
                "cm run: {} {}",
                line.card,
                blocked[&line.card.to_ascii_lowercase()]
            );
        }
        *self = Self::Finished;
    }
}
