//! Only the API document defines permissions. Slot names choose files, never powers.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::{Ctx, Error, Id, api};

#[derive(Clone, Deserialize, Serialize)]
pub struct Templates {
    scopes: BTreeMap<String, Vec<String>>,
    templates: BTreeMap<String, Vec<String>>,
}

#[derive(clap::Args)]
pub struct Selection {
    /// Repeat to combine lists. A single scope string also works.
    #[arg(long = "template", required = true)]
    pub choices: Vec<String>,
    /// Local TOML file with [templates] arrays of scope strings.
    #[arg(long)]
    pub templates: Option<PathBuf>,
}

impl Selection {
    pub fn resolve(&self) -> Result<Vec<String>, Error> {
        Templates::load(self.templates.as_deref())?.union(&self.choices)
    }
}

impl Templates {
    pub fn defaults() -> Result<&'static Self, Error> {
        static DATA: OnceLock<Result<Templates, String>> = OnceLock::new();
        DATA.get_or_init(|| {
            #[derive(Deserialize)]
            struct Document {
                #[serde(rename = "x-cm-grants")]
                grants: Templates,
            }
            let data = serde_json::from_str::<Document>(api::DOCUMENT)
                .map_err(|why| why.to_string())?
                .grants;
            let mut problems = Vec::new();
            for (name, list) in &data.templates {
                data.check(name, list, &mut problems);
            }
            for (name, bindings) in &data.scopes {
                if !(bindings.is_empty()
                    || bindings == &["epoch"]
                    || bindings == &["epoch", "lane"])
                {
                    problems.push(format!("{name}: unknown bindings {bindings:?}"));
                }
            }
            if problems.is_empty() {
                Ok(data)
            } else {
                Err(problems.join("\n"))
            }
        })
        .as_ref()
        .map_err(|why| Error::Input(format!("x-cm-grants: {why}")))
    }

    fn check(&self, name: &str, list: &[String], problems: &mut Vec<String>) {
        if let Err(why) = name.parse::<Id>() {
            problems.push(format!("template {name:?}: {why}"));
        }
        if list.is_empty() {
            problems.push(format!("{name}: empty scope list"));
        }
        let mut seen = BTreeSet::new();
        for action in list {
            if !self.scopes.contains_key(action) {
                problems.push(format!("{name}: unknown scope {action:?}"));
            }
            if !seen.insert(action) {
                problems.push(format!("{name}: duplicate scope {action:?}"));
            }
        }
    }

    pub fn load(file: Option<&Path>) -> Result<Self, Error> {
        let mut data = Self::defaults()?.clone();
        let Some(file) = file else { return Ok(data) };
        let text = std::fs::read_to_string(file).map_err(|why| Error::io(file, why))?;
        let table: toml::Table = toml::from_str(&text).map_err(|why: toml::de::Error| {
            Error::Input(format!("{}: {}", file.display(), why.message()))
        })?;
        let mut problems = Vec::new();
        for key in table.keys().filter(|key| *key != "templates") {
            problems.push(format!("unknown key {key:?}"));
        }
        if let Some(definitions) = table
            .get("templates")
            .and_then(toml::Value::as_table)
            .filter(|t| !t.is_empty())
        {
            for (name, value) in definitions {
                if data
                    .templates
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case(name))
                {
                    problems.push(format!("{name}: cannot shadow an existing template"));
                }
                let mut list = Vec::new();
                if let Some(values) = value.as_array() {
                    for (i, v) in values.iter().enumerate() {
                        match v.as_str() {
                            Some(s) => list.push(s.to_owned()),
                            None => problems.push(format!("{name}[{i}]: expected a scope string")),
                        }
                    }
                } else {
                    problems.push(format!("{name}: expected an array of scope strings"));
                }
                data.check(name, &list, &mut problems);
                data.templates.insert(name.clone(), list);
            }
        } else {
            problems.push("expected a nonempty [templates] table".into());
        }
        if problems.is_empty() {
            Ok(data)
        } else {
            Err(Error::Input(format!(
                "{}: {}",
                file.display(),
                problems.join("\n")
            )))
        }
    }

    pub fn show(&self, ctx: &Ctx) -> Result<(), Error> {
        ctx.show(self, || {
            let mut lines = vec!["Service slot   Default choice".to_owned()];
            for (slot, choice) in super::SERVICES {
                lines.push(format!("{slot:14} {choice}"));
            }
            lines.push(format!("--lane NAME    {}", super::WORKER));
            lines.push("Templates (combine with --template)".into());
            for (name, list) in &self.templates {
                lines.push(format!("{name}  {}", list.join(" ")));
            }
            lines.push("Single scopes and required bindings".to_owned());
            for (action, bindings) in &self.scopes {
                let bound = if bindings.is_empty() {
                    "none".into()
                } else {
                    bindings.join(" + ")
                };
                lines.push(format!("{action}  {bound}"));
            }
            lines.join("\n")
        })
    }

    pub fn list(&self, name: &str) -> Result<Vec<String>, Error> {
        self.union(&[name.to_owned()])
    }

    fn union(&self, choices: &[String]) -> Result<Vec<String>, Error> {
        let mut scopes = BTreeSet::new();
        let mut unknown = Vec::new();
        for choice in choices {
            if let Some(list) = self.templates.get(choice) {
                scopes.extend(list.iter().cloned());
            } else if self.scopes.contains_key(choice) {
                scopes.insert(choice.clone());
            } else {
                unknown.push(format!("{choice:?}"));
            }
        }
        if !unknown.is_empty() || scopes.is_empty() {
            return Err(Error::Input(format!(
                "unknown or empty template or scope {}. See cm token templates",
                unknown.join(", ")
            )));
        }
        Ok(scopes.into_iter().collect())
    }

    pub(super) fn bindings(&self, scopes: &[String]) -> Result<(bool, bool), Error> {
        let mut epoch = false;
        let mut lane = false;
        check_list(scopes)?;
        for scope in scopes {
            let bound = self
                .scopes
                .get(scope)
                .ok_or_else(|| Error::Input(format!("unknown scope {scope:?}")))?;
            epoch |= !bound.is_empty();
            lane |= bound.len() == 2;
        }
        Ok((epoch, lane))
    }
}

pub(super) fn check_list(scopes: &[String]) -> Result<(), Error> {
    if scopes.is_empty()
        || scopes.iter().any(|scope| scope.trim().is_empty())
        || scopes.windows(2).any(|p| p[0] >= p[1])
    {
        return Err(Error::Input(
            "scopes must be nonempty, sorted and unique".into(),
        ));
    }
    Ok(())
}
