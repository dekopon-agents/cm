//! A local observation of a named run. Readers never take either scheduling lock.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{OffsetDateTime, Rfc3339, history, stamp};
use crate::api::types::{CardLine, LaneDemand, Logged, Receipt};
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::id::{Id, same};
use crate::{setup, tokens};

const RECORD: &str = "motorcade.json";

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Holder {
    pid: u32,
    roots: Vec<Id>,
    since: String,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Record {
    holder: Holder,
    selection: Selection,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Selection {
    Epoch,
    Repository {
        repo: String,
        lineage: String,
        starts: BTreeMap<String, Decision>,
    },
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Decision {
    pub(super) lane: String,
    pub(super) start: Start,
}

impl Selection {
    fn repo(&self) -> Option<&str> {
        match self {
            Self::Epoch => None,
            Self::Repository { repo, .. } => Some(repo),
        }
    }

    fn start(&self, card: &str, lane: &str) -> Start {
        match self {
            Self::Epoch => Start::Held,
            Self::Repository { starts, .. } => starts
                .get(&card.to_ascii_lowercase())
                .filter(|decision| same(lane, &decision.lane))
                .map_or(Start::Unknown, |decision| decision.start),
        }
    }
}

pub(super) struct Publication {
    dir: PathBuf,
    record: Record,
    lock: Option<FileLock>,
}

impl Publication {
    pub(super) fn new(dir: &Path, roots: Vec<Id>, repo: Option<String>) -> Self {
        let holder = Holder {
            pid: std::process::id(),
            roots,
            since: stamp(tokens::now()),
        };
        let selection = match repo {
            None => Selection::Epoch,
            Some(repo) => Selection::Repository {
                repo,
                lineage: String::new(),
                starts: BTreeMap::new(),
            },
        };
        let mut publication = Self {
            dir: dir.to_owned(),
            record: Record { holder, selection },
            lock: None,
        };
        publication.publish();
        publication
    }

    pub(super) fn roots(&self) -> &[Id] {
        &self.record.holder.roots
    }

    pub(super) fn repo(&self) -> Option<&str> {
        self.record.selection.repo()
    }

    pub(super) fn start(&self, card: &str, lane: &str) -> Start {
        self.record.selection.start(card, lane)
    }

    pub(super) fn update(&mut self, current: &str, decisions: BTreeMap<String, Decision>) {
        if let Selection::Repository {
            lineage, starts, ..
        } = &mut self.record.selection
            && (self.lock.is_none() || lineage != current || *starts != decisions)
        {
            *lineage = current.to_owned();
            *starts = decisions;
            self.publish();
        }
    }

    fn publish(&mut self) {
        self.lock = match self.replace() {
            Ok(lock) => Some(lock),
            Err(error) => {
                tracing::warn!("cm motorcade: cannot show the local hold: {error}");
                None
            }
        };
    }

    // Publish a fresh, already locked inode. A reader probing a dead holder's file
    // cannot delay the next takeover, or read its details under the old lock.
    fn replace(&self) -> Result<FileLock, Error> {
        let path = self.dir.join(RECORD);
        let temp = setup::prepared(&self.dir, &self.record)?;
        let (file, name) = temp.into_parts();
        let lock = FileLock::lock(file).map_err(|e| Error::io(&path, e))?;
        name.persist(&path).map_err(|e| Error::io(&path, e.error))?;
        Ok(lock)
    }
}

impl Record {
    fn read(file: File, path: &Path) -> Result<Self, Error> {
        // Bound the live selection and a damaged record alike.
        const LIMIT: u64 = 4 * 1024 * 1024;
        let mut bytes = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io(path, e))?;
        if bytes.len() as u64 > LIMIT {
            return Err(Error::Input("motorcade record exceeds 4 MiB".into()));
        }
        let record: Self =
            serde_json::from_slice(&bytes).map_err(|e| Error::Input(e.to_string()))?;
        let holder = &record.holder;
        OffsetDateTime::parse(&holder.since, &Rfc3339)
            .map_err(|e| Error::Input(format!("invalid takeover time: {e}")))?;
        if holder.pid == 0 || holder.roots.is_empty() || !holder.since.ends_with('Z') {
            return Err(Error::Input(
                "expected a motorcade pid, roots and UTC takeover time".into(),
            ));
        }
        Ok(record)
    }
}

#[derive(Serialize, PartialEq)]
#[serde(untagged)]
enum Details {
    Known(Holder),
    Unreadable { error: String },
}

#[derive(Serialize)]
pub(crate) struct Motorcade {
    #[serde(flatten)]
    details: Details,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo: Option<String>,
    #[serde(skip)]
    selection: Selection,
    starts: BTreeMap<String, Start>,
}

#[derive(Deserialize, Serialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Start {
    Family,
    Free,
    Held,
    Unknown,
}

impl Start {
    pub(crate) fn plain(self) -> &'static str {
        match self {
            Self::Family => "first in line with the local motorcade",
            Self::Free => "new start outside the local motorcade’s repository",
            Self::Held => "new start held by the local motorcade",
            Self::Unknown => "local motorcade membership unknown",
        }
    }
}

impl Motorcade {
    pub(crate) fn read(epoch: &Id) -> Option<Self> {
        match Self::probe(epoch) {
            Ok(result) => result,
            Err(error) => {
                eprintln!("cm: cannot check the local motorcade: {error}");
                None
            }
        }
    }

    fn probe(epoch: &Id) -> Result<Option<Self>, Error> {
        let path = setup::state_dir(epoch)?.join(RECORD);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(&path, e)),
        };
        match file.try_lock_shared() {
            Ok(()) => return Ok(None),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => return Err(Error::io(&path, e)),
        }
        let (details, selection) = match Record::read(file, &path) {
            Ok(record) => (Details::Known(record.holder), record.selection),
            Err(error) => (
                Details::Unreadable {
                    error: error.to_string(),
                },
                Selection::Epoch,
            ),
        };
        Ok(Some(Self {
            details,
            repo: selection.repo().map(str::to_owned),
            selection,
            starts: BTreeMap::new(),
        }))
    }

    pub(super) fn scoped(&self) -> bool {
        self.repo.is_some()
    }

    pub(crate) fn same_holder(&self, other: &Self) -> bool {
        self.details == other.details && self.selection == other.selection
    }

    pub(crate) fn plain(&self) -> String {
        match &self.details {
            Details::Known(holder) => format!(
                "Local motorcade pid {} for {} since {} holds new starts{} outside these cards and their descendants.",
                holder.pid,
                names(&holder.roots),
                holder.since,
                self.repo
                    .as_ref()
                    .map_or_else(String::new, |repo| format!(" in {repo}"))
            ),
            Details::Unreadable { error } => {
                format!("Local motorcade active, holder details unreadable ({error}).")
            }
        }
    }

    pub(crate) fn start(&self, card: &str) -> Option<Start> {
        self.starts.get(card).copied()
    }

    pub(crate) fn epoch_roots(&self) -> Option<BTreeSet<String>> {
        match &self.details {
            Details::Known(holder) if !self.scoped() => Some(root_set(&holder.roots)),
            _ => None,
        }
    }

    pub(crate) async fn classify<'a>(
        &mut self,
        ancestry: &mut Ancestry,
        candidates: impl Iterator<Item = (&'a str, &'a str)>,
        lookup: &mut Lookup<'_>,
    ) {
        let Details::Known(holder) = &self.details else {
            self.starts
                .extend(candidates.map(|(card, _)| (card.to_owned(), Start::Unknown)));
            return;
        };
        if let Selection::Repository { lineage, .. } = &self.selection {
            for (card, lane) in candidates {
                let start = match lookup {
                    Lookup::Why { lineage: read, .. } if *read != lineage => Start::Unknown,
                    _ => self.selection.start(card, lane),
                };
                self.starts.insert(card.to_owned(), start);
            }
            return;
        }
        let roots = root_set(&holder.roots);
        for (card, _) in candidates {
            let start = ancestry.epoch_start(&roots, card, lookup).await;
            if start != Start::Family {
                self.starts.insert(card.to_owned(), start);
            }
        }
    }
}

pub(super) fn names(cards: &[Id]) -> String {
    cards.iter().map(Id::as_str).collect::<Vec<_>>().join(", ")
}

pub(super) fn root_set(roots: &[Id]) -> BTreeSet<String> {
    roots
        .iter()
        .map(|id| id.as_str().to_ascii_lowercase())
        .collect()
}

#[derive(Default)]
pub(crate) struct Ancestry(BTreeMap<String, Vec<String>>);

pub(crate) enum Lookup<'a> {
    Board,
    Why {
        epoch: &'a Id,
        lineage: &'a str,
        remaining: usize,
    },
    Run {
        epoch: &'a Id,
        lineage: &'a str,
    },
}

pub(super) enum Membership {
    Inside,
    Outside,
    Unknown,
}

fn links(line: &CardLine) -> Vec<String> {
    line.subject
        .iter()
        .chain(&line.parent)
        .map(|id| id.to_ascii_lowercase())
        .collect()
}

impl Ancestry {
    pub(crate) fn record(&mut self, line: &CardLine) {
        self.0.insert(line.card.to_ascii_lowercase(), links(line));
    }

    pub(crate) async fn epoch_start(
        &mut self,
        roots: &BTreeSet<String>,
        card: &str,
        lookup: &mut Lookup<'_>,
    ) -> Start {
        match self.membership(roots, card, lookup).await {
            Ok(Membership::Inside) => Start::Family,
            Ok(Membership::Outside) => Start::Held,
            Ok(Membership::Unknown) => Start::Unknown,
            Err(error) => {
                tracing::debug!(%error, "checking motorcade ancestry of {card}");
                Start::Unknown
            }
        }
    }

    /// A named claim can take an earlier descendant. Check the original
    /// order, including pending starts, before giving the family priority.
    pub(super) fn check_claims(
        &self,
        lane: &LaneDemand,
        events: &[Logged],
        decisions: &mut BTreeMap<String, Decision>,
    ) {
        let mut deferred = BTreeMap::new();
        let mut unresolved = None;
        for card in &lane.claimable {
            let key = card.to_ascii_lowercase();
            let start = match decisions.get_mut(&key) {
                Some(decision) if same(&lane.lane, &decision.lane) => {
                    if matches!(decision.start, Start::Family | Start::Free) {
                        if let Some(&reason) = deferred.get(&key) {
                            decision.start = reason;
                        } else if let Some(earlier) = unresolved {
                            tracing::info!(
                                "cm motorcade: cannot rule out claiming {earlier} through {card} on {}. Checking again next pass",
                                lane.lane
                            );
                            decision.start = Start::Unknown;
                        }
                    }
                    decision.start
                }
                _ => {
                    tracing::info!(
                        "cm motorcade: {card} missing from {} on the board. Checking again next pass",
                        lane.lane
                    );
                    Start::Unknown
                }
            };
            if unresolved.is_none() && matches!(start, Start::Held | Start::Unknown) {
                let mut pending = vec![key];
                while let Some(id) = pending.pop() {
                    // A finished bug can be absent even on the first pass. Its
                    // ask receipt proves the subject without another card read.
                    let parents = match self.0.get(&id) {
                        Some(links) => links.clone(),
                        None => match events.iter().rev().find_map(|row| match &row.receipt {
                            Some(Receipt::Asked(ask)) if same(&ask.bug, &id) => Some(&ask.card),
                            _ => None,
                        }) {
                            Some(subject) => vec![subject.to_ascii_lowercase()],
                            None => {
                                // Any later name on this lane could be above the gap.
                                unresolved.get_or_insert(card.as_str());
                                break;
                            }
                        },
                    };
                    for parent in parents {
                        if let Entry::Vacant(entry) = deferred.entry(parent.clone()) {
                            entry.insert(start);
                            pending.push(parent);
                        }
                    }
                }
            }
        }
    }

    pub(super) async fn membership(
        &mut self,
        roots: &BTreeSet<String>,
        card: &str,
        lookup: &mut Lookup<'_>,
    ) -> Result<Membership, Error> {
        let mut pending = vec![card.to_ascii_lowercase()];
        let mut seen = BTreeSet::new();
        let mut result = Membership::Outside;
        while let Some(id) = pending.pop() {
            if roots.contains(&id) {
                return Ok(Membership::Inside);
            }
            if !seen.insert(id.clone()) {
                continue;
            }
            let parents = match self.0.entry(id) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let (epoch, lineage) = match lookup {
                        Lookup::Run { epoch, lineage } => (*epoch, *lineage),
                        Lookup::Why {
                            epoch,
                            lineage,
                            remaining,
                        } if *remaining > 0 => {
                            *remaining -= 1;
                            (*epoch, *lineage)
                        }
                        _ => {
                            result = Membership::Unknown;
                            continue;
                        }
                    };
                    let view = history::standing(epoch, entry.key()).await?;
                    if view.lineage != lineage {
                        return Err(Error::Input(
                            "the epoch lineage changed while reading card ancestry".into(),
                        ));
                    }
                    if !same(&view.line.card, entry.key()) {
                        return Err(Error::Input(format!(
                            "expected {}, got {}",
                            entry.key(),
                            view.line.card
                        )));
                    }
                    entry.insert(links(&view.line))
                }
            };
            pending.extend(parents.iter().cloned());
        }
        Ok(result)
    }
}
