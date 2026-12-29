//! Expand the lane table before validating release names, shared selectors and journals.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};

use toml::Value;

use super::{Release, Settings, deploy};
use crate::adjudicate::why::repository_name;
use crate::lanes::Lanes;

pub(super) const NAME: &str = "{name}";

/// Substitute in values only, after TOML has parsed keys, escapes and nesting.
fn fill(value: &mut Value, name: &str) {
    match value {
        Value::String(s) => *s = s.replace(NAME, name),
        Value::Array(values) => values.iter_mut().for_each(|v| fill(v, name)),
        Value::Table(table) => table.iter_mut().for_each(|(_, v)| fill(v, name)),
        _ => {}
    }
}

#[derive(Default)]
pub(in crate::run) struct Table {
    pub(in crate::run) rows: Settings,
    pub(super) generated: BTreeSet<String>,
    pub(in crate::run) problems: Vec<String>,
    pub(in crate::run) pins: deploy::PinFiles,
}

impl Table {
    pub(in crate::run) fn expand(
        written: Option<Settings>,
        each: Option<Value>,
        lanes: Option<&Lanes>,
    ) -> Self {
        let mut table = Self::default();
        if let Some(rows) = written {
            if rows.is_empty() || rows.values().any(|v| !v.is_table()) {
                table
                    .problems
                    .push("Move the bare [release] table under [release.<name>].".to_owned());
            } else {
                table.rows = rows;
            }
        }
        let Some(each) = each else { return table };
        let Some(each) = each.as_table().filter(|t| !t.is_empty()) else {
            table
                .problems
                .push("Put each pattern under [release-each.<name>].".to_owned());
            return table;
        };
        let exceptions: BTreeSet<_> = table
            .rows
            .values()
            .filter_map(|v| v.get("repository")?.as_str())
            .map(str::to_ascii_lowercase)
            .collect();
        let repos: BTreeSet<_> = lanes
            .into_iter()
            .flat_map(|t| &t.body.lanes)
            .flat_map(|lane| &lane.head().repos)
            .map(|r| r.to_ascii_lowercase())
            .collect();
        let mut matched = BTreeMap::new();
        for (key, value) in each {
            let label = format!("[release-each.{key}]");
            if key.is_empty() {
                table
                    .problems
                    .push("Give [release-each.<name>] a name.".to_owned());
            }
            let Value::Table(mut template) = value.clone() else {
                table
                    .problems
                    .push(format!("{label}: expected a table with repositories"));
                continue;
            };
            let Some(Value::String(pattern)) = template.remove("repositories") else {
                table.problems.push(format!(
                    "{label}: set repositories to a pattern such as \"acme/plugin-*\""
                ));
                continue;
            };
            let pattern = pattern.to_ascii_lowercase();
            let Some((prefix, suffix)) = pattern.split_once('*').filter(|(_, s)| !s.contains('*'))
            else {
                table
                    .problems
                    .push(format!("{label}: repositories needs exactly one '*'"));
                continue;
            };
            if !repository_name(&pattern.replace('*', "x")) {
                table.problems.push(format!(
                    "{label}: use an owner/name pattern for repositories"
                ));
                continue;
            }
            if template
                .insert("repository".into(), Value::String(pattern.clone()))
                .is_some()
            {
                table.problems.push(format!(
                    "{label}: remove repository, repositories supplies it"
                ));
            }
            // Validate even a template whose matches all have exceptions.
            let parsed = match Value::Table(template.clone()).try_into::<Release>() {
                Ok(row) => {
                    if let Some(s) = &row.deploy
                        && s.enabled
                        && !s.lines.iter().any(|l| l.contains(NAME))
                    {
                        table.problems.push(format!(
                            "{label}: include {NAME} in a deploy pin line to identify installed releases"
                        ));
                    }
                    Some(row)
                }
                Err(e) => {
                    table.problems.push(format!(
                        "{label}: {}",
                        crate::run::repeat::settings_detail(e.message())
                    ));
                    None
                }
            };
            let mut any = false;
            for repo in &repos {
                let Some(name) = repo
                    .strip_prefix(prefix)
                    .and_then(|r| r.strip_suffix(suffix))
                else {
                    continue;
                };
                any = true;
                if let Some(other) = matched.insert(repo, label.clone()) {
                    table
                        .problems
                        .push(format!("{other} and {label} both match {repo}"));
                }
                let Some(row) = &parsed else { continue };
                if let Some(deploy) = &row.deploy {
                    table.pins.include(deploy, name);
                }
                if !exceptions.contains(repo) {
                    table.insert(&label, &template, repo, name);
                }
            }
            if !any && lanes.is_some() {
                table.problems.push(format!(
                    "{label}: {pattern:?} matches no repository in the lane table"
                ));
            }
        }
        table
    }

    fn insert(&mut self, label: &str, template: &toml::Table, repo: &str, name: &str) {
        match self.rows.entry(name.to_owned()) {
            Entry::Occupied(entry) => {
                let other = entry.get().get("repository").and_then(Value::as_str);
                if other != Some(repo) {
                    self.problems.push(format!(
                        "{label}: {repo} would reuse release name {name:?} belonging to {}",
                        other.unwrap_or("another row")
                    ));
                }
            }
            Entry::Vacant(entry) => {
                let mut row = template.clone();
                row.insert("repository".into(), Value::String(repo.to_owned()));
                let mut value = Value::Table(row);
                fill(&mut value, name);
                entry.insert(value);
                self.generated.insert(name.to_owned());
            }
        }
    }
}
