//! One read of each shared pin file per pass. The deploy opens against the very head
//! that showed the installation, even when other rows have run in between.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::super::{Class, Gh, Release, each::NAME};
use super::{HOLES, Problem, Settings, unfill, unfill_with};

#[derive(Default)]
pub(super) enum Installation {
    #[default]
    Written,
    Installed(Arc<Snapshot>),
    Absent,
    Unread(String),
}

pub(super) struct Snapshot {
    pub(super) head: String,
    pub(super) text: String,
}

impl Snapshot {
    fn read(repo: &str, file: &str, class: Class) -> Result<Self, Problem> {
        let gh = Gh {
            dir: Path::new("."),
            repo,
        };
        let head = gh.main_with(class)?;
        let path = gh.contents_path(file, &head);
        let text = Gh::decode(gh.api_with(&path, class)?, &path)?;
        Ok(Self { head, text })
    }
}

/// The unexpanded lines of every template writing the same repository and file.
#[derive(Default)]
pub(in crate::run) struct PinFiles(BTreeMap<(String, String), BTreeSet<String>>);

impl PinFiles {
    pub(in crate::run) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(in crate::run::release) fn include(&mut self, s: &Settings, name: &str) {
        if s.enabled {
            let target = (
                s.repository.replace(NAME, name).to_ascii_lowercase(),
                s.file.replace(NAME, name),
            );
            self.0
                .entry(target)
                .or_default()
                .extend(s.lines.iter().filter(|line| line.contains(NAME)).cloned());
        }
    }

    /// The warnings are advisory. A failed read holds only new deploys to this file.
    pub(in crate::run) fn inspect(
        &self,
        rows: &mut [Release],
        until: Option<Instant>,
    ) -> BTreeMap<String, String> {
        let mut warnings = BTreeMap::new();
        for ((repo, file), templates) in &self.0 {
            let target = format!("{repo}/{file}");
            let writers = rows.iter_mut().filter_map(|row| {
                let s = row.deploy.as_mut()?;
                (s.enabled && s.repository.eq_ignore_ascii_case(repo) && s.file == *file)
                    .then_some((row.generated, s))
            });
            let class = until.map_or(Class::Local, Class::Until);
            let result = if until.is_some_and(|end| end <= Instant::now()) {
                Err(Problem::File("pin check timed out".to_owned()))
            } else {
                Snapshot::read(repo, file, class)
            };
            let pins = match result {
                Ok(pins) => Arc::new(pins),
                Err(error) => {
                    let why = format!("cannot read {target} to check pins: {error}");
                    for (generated, s) in writers {
                        if generated {
                            s.installation = Installation::Unread(why.clone());
                        }
                    }
                    warnings.insert(format!("pins in {target}"), why);
                    continue;
                }
            };
            let mut uncovered = BTreeMap::new();
            for line in pins.text.lines().map(str::trim) {
                for template in templates {
                    if let Some(name) = pin_name(template.trim(), line) {
                        uncovered.insert(line, name);
                    }
                }
            }
            for (generated, s) in writers {
                let matches = |line: &str| s.lines.iter().any(|t| unfill(t.trim(), line).is_some());
                uncovered.retain(|line, _| !matches(line));
                if generated {
                    s.installation = if s.lines.iter().all(|t| {
                        pins.text
                            .lines()
                            .any(|l| unfill(t.trim(), l.trim()).is_some())
                    }) {
                        Installation::Installed(pins.clone())
                    } else {
                        Installation::Absent
                    };
                }
            }
            for name in uncovered.into_values() {
                warnings.insert(
                    format!("pin {name} in {target}"),
                    format!("{target} pins {name} but no cm deploy row covers it"),
                );
            }
        }
        warnings
    }
}

fn pin_name(template: &str, line: &str) -> Option<String> {
    let mut fields = unfill_with(template, line, Some(NAME))?
        .into_iter()
        .filter_map(|(i, value)| (i == HOLES.len()).then_some(value));
    let name = fields.next()?;
    fields.all(|other| other == name).then_some(name)
}
