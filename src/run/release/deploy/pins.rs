//! One read of each shared pin file per pass. The deploy opens against the very head
//! that showed the installation, even when other rows have run in between.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use super::super::{Class, Gh, Release, each::NAME};
use super::{HOLES, Problem, Settings, Version, is_digest, unfill, unfill_with};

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
                uncovered.retain(|line, _| !s.lines.iter().any(|t| matches_pin(t.trim(), line)));
                if generated {
                    s.installation = if s
                        .lines
                        .iter()
                        .all(|t| pins.text.lines().any(|l| matches_pin(t.trim(), l.trim())))
                    {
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

/// A literal prefix alone does not identify a pin. For example, in
/// `wind-speed-1.0.0`, `speed-1.0.0` cannot be the version of `wind`.
fn matches_pin(template: &str, line: &str) -> bool {
    unfill(template, line).is_some_and(|fields| {
        fields.iter().all(|(i, value)| match HOLES[*i] {
            "{core}" | "{chart}" => Version::parse(value).is_some(),
            "{digest}" => is_digest(value),
            _ => false,
        })
    })
}

fn pin_name(template: &str, line: &str) -> Option<String> {
    // Read up to the first name, then try each possible end of it. The
    // separator may occur in the name itself. Substitute every occurrence
    // and use the same test as an expanded row, including for repeated names.
    let end = template.find(NAME)? + NAME.len();
    let (_, rest) = unfill_with(&template[..end], line, Some(NAME))?.pop()?;
    let separator = template[end..].split('{').next()?;
    rest.rmatch_indices(separator)
        .map(|(at, _)| &rest[..at])
        .find(|name| !name.is_empty() && matches_pin(&template.replace(NAME, name), line))
        .map(str::to_owned)
}
