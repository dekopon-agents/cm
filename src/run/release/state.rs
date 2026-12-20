//! Both journals use the same envelope. Resolve both old single-release files before
//! writing either. A release omitted from the settings keeps its entry across passes.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{Kept, Release, Settings, deploy};
use crate::error::Error;
use crate::id::Id;

#[derive(Default, Deserialize, Serialize)]
struct Entries<T> {
    releases: BTreeMap<String, T>,
    /// An old release whose repository has no table yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    legacy: Option<T>,
}

pub(super) struct File<T> {
    path: PathBuf,
    entries: Entries<T>,
}

impl<T: Default + DeserializeOwned + Serialize> File<T> {
    fn read(path: PathBuf) -> Result<Self, Error> {
        let entries = match fs::read(&path) {
            Ok(bytes) => {
                let invalid = |e| Error::Input(format!("{}: {e}", path.display()));
                let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(invalid)?;
                if value.get("releases").is_some() {
                    serde_json::from_value(value).map_err(invalid)?
                } else {
                    Entries {
                        legacy: Some(serde_json::from_value(value).map_err(invalid)?),
                        ..Entries::default()
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Entries::default(),
            Err(e) => return Err(Error::io(&path, e)),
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

    fn adopt(
        &mut self,
        settings: &[Release],
        matches: impl Fn(&Release, &T) -> bool,
        rename: impl FnOnce(&mut T, &str) -> Result<(), Error>,
        problems: &mut Vec<String>,
    ) -> Result<bool, Error> {
        let Some(mut old) = self.entries.legacy.take() else {
            return Ok(false);
        };
        let names: Vec<_> = settings
            .iter()
            .filter(|s| matches(s, &old))
            .map(|s| s.name.as_str())
            .collect();
        match names.as_slice() {
            [] => {
                self.entries.legacy = Some(old);
                return Ok(false);
            }
            [name] if !self.entries.releases.contains_key(*name) => {
                rename(&mut old, name)?;
                self.entries.releases.insert((*name).to_owned(), old);
            }
            _ => {
                problems.push(format!(
                    "{}: ambiguous legacy state for {}",
                    self.path.display(),
                    names.join(", ")
                ));
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn get(&self, name: &str) -> Option<&T> {
        self.entries.releases.get(name)
    }

    /// A later release must never persist a change this release failed to save.
    pub(super) fn put(&mut self, name: &str, kept: T) -> Result<(), Error> {
        let previous = self.entries.releases.insert(name.to_owned(), kept);
        self.save().inspect_err(|_| {
            if let Some(previous) = previous {
                self.entries.releases.insert(name.to_owned(), previous);
            } else {
                self.entries.releases.remove(name);
            }
        })
    }
}

pub(in crate::run) struct Files {
    pub(super) releases: File<Kept>,
    pub(super) deploys: Option<File<deploy::Kept>>,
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
    epoch: &Id,
    table: Settings,
) -> Result<(Vec<Release>, Files), PrepareError> {
    let mut problems = Vec::new();
    let settings = super::settings(table, &mut problems);
    if !problems.is_empty() {
        return Err(PrepareError::Invalid(Error::Input(problems.join(". "))));
    }
    let dir = crate::setup::state_dir(epoch)?;
    let mut releases = File::read(dir.join("release.json"))?;
    // A broken deploy journal must never be replaced with an empty one. Keep
    // cutting releases that have no deploy to resume.
    let mut deploys = match File::read(dir.join("deploy.json")) {
        Ok(file) => Some(file),
        Err(error) if settings.iter().all(|s| s.deploy.is_none()) => {
            tracing::info!("cm run: deploy: {error}, trying again next pass");
            None
        }
        Err(error) => return Err(error.into()),
    };
    let release = releases.adopt(
        &settings,
        |s, old: &Kept| s.repository.eq_ignore_ascii_case(&old.repository),
        |_, _| Ok(()),
        &mut problems,
    )?;
    let deploy = if let Some(file) = &mut deploys {
        file.adopt(
            &settings,
            |s, _| s.deploy.is_some(),
            deploy::rename_cards,
            &mut problems,
        )?
    } else {
        false
    };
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
    if !problems.is_empty() {
        return Err(PrepareError::Invalid(Error::Input(problems.join(". "))));
    }
    if release {
        releases.save()?;
    }
    if deploy && let Some(file) = &deploys {
        file.save()?;
    }
    Ok((settings, Files { releases, deploys }))
}
