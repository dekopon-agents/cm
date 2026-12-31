//! Both journals keep entries by release name, even for releases omitted from settings.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{Kept, Release, Table, deploy};
use crate::error::Error;

#[derive(Default, Deserialize, Serialize)]
struct Entries<T> {
    releases: BTreeMap<String, T>,
}

pub(super) struct File<T> {
    pub(super) path: PathBuf,
    entries: Entries<T>,
}

impl<T: Default + DeserializeOwned + Serialize> File<T> {
    fn read(path: PathBuf) -> Result<Self, PrepareError> {
        let entries = match fs::read(&path) {
            Ok(bytes) => {
                let invalid = |e| Error::Input(format!("{}: {e}", path.display()));
                let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(invalid)?;
                if value.is_object() && value.get("releases").is_none() {
                    return Err(PrepareError::Invalid(Error::Input(format!(
                        "{}: refusing old single-release state",
                        path.display()
                    ))));
                }
                serde_json::from_value(value).map_err(invalid)?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Entries::default(),
            Err(e) => return Err(Error::io(&path, e).into()),
        };
        Ok(Self { path, entries })
    }

    fn save(&self) -> Result<(), Error> {
        let bytes = serde_json::to_vec_pretty(&self.entries)
            .map_err(|e| Error::Input(format!("{}: {e}", self.path.display())))?;
        let part = self.path.with_extension("part");
        self.path
            .parent()
            .map_or(Ok(()), fs::create_dir_all)
            .and_then(|()| fs::write(&part, bytes))
            .and_then(|()| fs::rename(&part, &self.path))
            .map_err(|e| Error::io(&self.path, e))
    }

    pub(super) fn get(&self, name: &str) -> Option<&T> {
        self.entries.releases.get(name)
    }

    /// A later release must never persist a change this release failed to save.
    pub(super) fn put(&mut self, name: &str, kept: T) -> Result<(), Error> {
        self.put_many([(name.to_owned(), kept)])
    }

    /// The release rows of one deploy change together, in one rename.
    pub(super) fn put_many(
        &mut self,
        changes: impl IntoIterator<Item = (String, T)>,
    ) -> Result<(), Error> {
        let previous: Vec<_> = changes
            .into_iter()
            .map(|(name, kept)| {
                let was = self.entries.releases.insert(name.clone(), kept);
                (name, was)
            })
            .collect();
        self.save().inspect_err(|_| {
            for (name, was) in previous.into_iter().rev() {
                if let Some(previous) = was {
                    self.entries.releases.insert(name, previous);
                } else {
                    self.entries.releases.remove(&name);
                }
            }
        })
    }
}

pub(in crate::run) struct Files {
    pub(super) releases: File<Kept>,
    pub(super) deploys: Option<File<deploy::Kept>>,
}

impl Files {
    /// Whether the release `name`, or its deploy, is under way.
    pub(in crate::run) fn in_flight(&self, name: &str) -> bool {
        let deploy = self.deploys.as_ref().and_then(|file| file.get(name));
        self.releases.get(name).is_some_and(Kept::in_flight)
            || deploy.is_some_and(deploy::Kept::in_flight)
    }
}

pub(in crate::run) enum PrepareError {
    Invalid(Error),
    Journal(Error),
}

impl From<Error> for PrepareError {
    fn from(error: Error) -> Self {
        Self::Journal(error)
    }
}

pub(in crate::run) fn prepare(
    dir: &Path,
    table: &Table,
) -> Result<(Vec<Release>, Files), PrepareError> {
    let mut problems = table.problems.clone();
    let settings = super::settings(table, &mut problems);
    // Check both files even when one is unreadable or no release is configured.
    let releases = File::<Kept>::read(dir.join("release.json"));
    let deploys = File::read(dir.join("deploy.json"));
    for error in [releases.as_ref().err(), deploys.as_ref().err()] {
        if let Some(PrepareError::Invalid(error)) = error {
            problems.push(error.to_string());
        }
    }
    if let Ok(releases) = &releases {
        for s in &settings {
            if let Some(kept) = releases.get(&s.name)
                && !s.repository.eq_ignore_ascii_case(&kept.repository)
            {
                problems.push(format!(
                    "release.json: {} already belongs to {}",
                    s.name, kept.repository
                ));
            }
        }
    }
    if !problems.is_empty() {
        return Err(PrepareError::Invalid(Error::Input(problems.join(". "))));
    }
    let releases = releases?;
    // A broken deploy journal must never be replaced with an empty one. Keep
    // cutting releases that have no deploy to resume.
    let deploys = match deploys {
        Ok(file) => Some(file),
        Err(PrepareError::Journal(error)) if settings.iter().all(|s| s.deploy.is_none()) => {
            tracing::info!("cm run: deploy: {error}, trying again next pass");
            None
        }
        Err(error) => return Err(error),
    };
    Ok((settings, Files { releases, deploys }))
}
