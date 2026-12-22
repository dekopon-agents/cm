//! Defaults for the operator's commands, apart from credentials and runner settings.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::Error;
use crate::id::Id;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Config {
    pub(crate) epoch: Option<Id>,
    /// The API's address, used when `CM_API` is not set.
    pub(crate) api: Option<String>,
    pub(crate) lanes: Option<PathBuf>,
    settings: Option<PathBuf>,
}

impl Config {
    pub(crate) fn read() -> Result<Self, Error> {
        let Some(dir) = directory() else {
            return Ok(Self::default());
        };
        let path = dir.join("config.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|why| Error::Config {
                path,
                why: Box::new(why),
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(Error::io(&path, error)),
        }
    }

    pub(crate) fn lanes(&self) -> Result<PathBuf, Error> {
        path(self.lanes.as_deref(), "lanes.toml")
    }

    pub(crate) fn settings(&self) -> Result<PathBuf, Error> {
        path(self.settings.as_deref(), "settings.toml")
    }
}

fn directory() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .map(|root| root.join("cm"))
}

fn path(given: Option<&Path>, default: &str) -> Result<PathBuf, Error> {
    directory()
        .map(|dir| dir.join(given.unwrap_or_else(|| Path::new(default))))
        .ok_or(Error::MissingConfigDirectory)
}
