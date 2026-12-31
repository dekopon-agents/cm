//! A local observation of a named run. Readers never take either scheduling lock.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{File, TryLockError};
use std::io::{ErrorKind, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{OffsetDateTime, Rfc3339, history, stamp};
use crate::api::types::CardLine;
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

// Publish a fresh, already locked inode. A reader probing a dead holder's file
// cannot delay the next takeover, or read its details under the old lock.
pub(super) fn publish(dir: &Path, roots: &[Id]) -> Result<FileLock, Error> {
    let holder = Holder {
        pid: std::process::id(),
        roots: roots.to_vec(),
        since: stamp(tokens::now()),
    };
    let path = dir.join(RECORD);
    let temp = setup::prepared(dir, &holder)?;
    let (file, name) = temp.into_parts();
    let lock = FileLock::lock(file).map_err(|e| Error::io(&path, e))?;
    name.persist(&path).map_err(|e| Error::io(&path, e.error))?;
    Ok(lock)
}

impl Holder {
    fn read(file: File, path: &Path) -> Result<Self, Error> {
        // The roots fit in the command line. Bound a damaged record too.
        const LIMIT: u64 = 4 * 1024 * 1024;
        let mut bytes = Vec::new();
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| Error::io(path, e))?;
        if bytes.len() as u64 > LIMIT {
            return Err(Error::Input("motorcade record exceeds 4 MiB".into()));
        }
        let holder: Self =
            serde_json::from_slice(&bytes).map_err(|e| Error::Input(e.to_string()))?;
        OffsetDateTime::parse(&holder.since, &Rfc3339)
            .map_err(|e| Error::Input(format!("invalid takeover time: {e}")))?;
        if holder.pid == 0 || holder.roots.is_empty() || !holder.since.ends_with('Z') {
            return Err(Error::Input(
                "expected a motorcade pid, roots and UTC takeover time".into(),
            ));
        }
        Ok(holder)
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
    starts: BTreeMap<String, Start>,
}

#[derive(Serialize, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Start {
    Held,
    Unknown,
}

impl Start {
    pub(crate) fn plain(self) -> &'static str {
        match self {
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
        let details = match Holder::read(file, &path) {
            Ok(holder) => Details::Known(holder),
            Err(error) => Details::Unreadable {
                error: error.to_string(),
            },
        };
        Ok(Some(Self {
            details,
            starts: BTreeMap::new(),
        }))
    }

    pub(crate) fn same_holder(&self, other: &Self) -> bool {
        self.details == other.details
    }

    pub(crate) fn plain(&self) -> String {
        match &self.details {
            Details::Known(holder) => format!(
                "Local motorcade pid {} for {} since {} holds new starts outside these cards and their descendants.",
                holder.pid,
                names(&holder.roots),
                holder.since
            ),
            Details::Unreadable { error } => {
                format!("Local motorcade active, holder details unreadable ({error}).")
            }
        }
    }

    pub(crate) fn start(&self, card: &str) -> Option<Start> {
        self.starts.get(card).copied()
    }

    pub(crate) async fn classify<'a>(
        &mut self,
        ancestry: &mut Ancestry,
        candidates: impl Iterator<Item = &'a str>,
        mut lookup: Lookup<'_>,
    ) {
        let Details::Known(holder) = &self.details else {
            self.starts
                .extend(candidates.map(|card| (card.to_owned(), Start::Unknown)));
            return;
        };
        let roots = root_set(&holder.roots);
        for card in candidates {
            let start = match ancestry.membership(&roots, card, &mut lookup).await {
                Ok(Membership::Inside) => continue,
                Ok(Membership::Outside) => Start::Held,
                Ok(Membership::Unknown) => Start::Unknown,
                Err(error) => {
                    tracing::debug!(%error, "checking motorcade ancestry of {card}");
                    Start::Unknown
                }
            };
            self.starts.insert(card.to_owned(), start);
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
                    if matches!(lookup, Lookup::Why { .. }) && !same(&view.line.card, entry.key()) {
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
