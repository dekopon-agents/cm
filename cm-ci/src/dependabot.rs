//! Whether a Dependabot commit updates only patches, read from its message: the list of
//! dependencies that ends it, and the versions its `Bumps` and `Updates` lines give for those
//! the list has no `update-type` for. Dependabot leaves it out for indirect crates.

use std::fmt;

use crate::version::Version;

const LIST: &str = "updated-dependencies:";
const END: &str = "...";
const PATCH: &str = "version-update:semver-patch";

/// Why an update waits for a person.
#[derive(Debug)]
pub enum Wait {
    /// The message lists no dependencies.
    Unlisted,
    /// The list has a line that does not read, or stops before its end.
    List(String),
    /// Dependabot says the update is no patch.
    Level { name: String, update_type: String },
    /// Neither an `update-type` nor versions that read.
    Unversioned(String),
    Versions {
        name: String,
        from: Version,
        to: Version,
    },
}

impl fmt::Display for Wait {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unlisted => write!(f, "the message lists no {LIST}"),
            Self::List(line) => write!(f, "{LIST} does not read at {line:?}"),
            Self::Level { name, update_type } => write!(f, "{name} is a {update_type:?}"),
            Self::Unversioned(name) => write!(
                f,
                "{name} has no update-type, and the message does not give its versions as from \
                 X.Y.Z to X.Y.Z"
            ),
            Self::Versions { name, from, to } => {
                write!(f, "{name} from {from} to {to} is not a patch")
            }
        }
    }
}

struct Dependency<'a> {
    name: &'a str,
    update_type: Option<&'a str>,
}

/// Every dependency `message` lists is a patch, or why each that is not waits.
pub fn patches(message: &str) -> Result<(), Vec<Wait>> {
    let lines: Vec<&str> = message.lines().collect();
    let at = lines.iter().rposition(|line| *line == LIST);
    let Some((said, list)) = at.map(|at| (&lines[..at], &lines[at + 1..])) else {
        return Err(vec![Wait::Unlisted]);
    };
    let listed = listed(list).map_err(|wait| vec![wait])?;
    let waits: Vec<Wait> = listed.iter().flat_map(|one| waits(one, said)).collect();
    if waits.is_empty() { Ok(()) } else { Err(waits) }
}

fn listed<'a>(list: &[&'a str]) -> Result<Vec<Dependency<'a>>, Wait> {
    let mut dependencies: Vec<Dependency> = Vec::new();
    for line in list {
        if *line == END {
            return match dependencies.is_empty() {
                true => Err(Wait::Unlisted),
                false => Ok(dependencies),
            };
        }
        let unread = || Wait::List((*line).to_owned());
        let (first, field) = match line.strip_prefix("- ") {
            Some(field) => (true, field),
            None => (false, line.strip_prefix("  ").ok_or_else(unread)?),
        };
        let (key, value) = field.split_once(':').ok_or_else(unread)?;
        let value = value.trim().trim_matches(['"', '\'']);
        match (first, key, dependencies.last_mut()) {
            (true, "dependency-name", _) if !value.is_empty() => dependencies.push(Dependency {
                name: value,
                update_type: None,
            }),
            (false, "update-type", Some(last)) => last.update_type = Some(value),
            (false, _, Some(_)) => {}
            _ => return Err(unread()),
        }
    }
    Err(Wait::List("the end of the message".to_owned()))
}

fn waits(dependency: &Dependency, said: &[&str]) -> Vec<Wait> {
    let name = dependency.name.to_owned();
    match dependency.update_type {
        Some(PATCH) => return Vec::new(),
        Some(other) => {
            let update_type = other.to_owned();
            return vec![Wait::Level { name, update_type }];
        }
        None => {}
    }
    // A crate locked at more than one version may have a line for each.
    let changes: Option<Vec<_>> = said
        .iter()
        .filter_map(|line| change(line, dependency.name))
        .map(versions)
        .collect();
    match changes {
        Some(changes) if !changes.is_empty() => changes
            .into_iter()
            .filter(|(from, to)| !to.is_patch_of(*from))
            .map(|(from, to)| Wait::Versions {
                name: name.clone(),
                from,
                to,
            })
            .collect(),
        _ => vec![Wait::Unversioned(name)],
    }
}

/// What `line` says of the versions of `name`: the rest of an `Updates` line, or the first
/// sentence of a `Bumps` line that is about one crate.
fn change<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    if let Some(rest) = line.strip_prefix("Updates `") {
        return rest.strip_prefix(name)?.strip_prefix("` ");
    }
    let rest = line.strip_prefix("Bumps ")?;
    // A crate whose source Dependabot did not find has no link.
    let rest = match rest.strip_prefix('[') {
        Some(link) => {
            let link = link.strip_prefix(name)?.strip_prefix("](")?;
            link.split_once(") ")?.1
        }
        None => rest.strip_prefix(name)?.strip_prefix(' ')?,
    };
    let sentence = rest.split_once(". ").map_or(rest, |(first, _)| first);
    let sentence = sentence.strip_suffix('.').unwrap_or(sentence);
    sentence.starts_with("from ").then_some(sentence)
}

/// The versions in `from X.Y.Z to X.Y.Z`, each without its build metadata.
fn versions(change: &str) -> Option<(Version, Version)> {
    let (from, to) = change.strip_prefix("from ")?.split_once(" to ")?;
    let read = |text: &str| text.split('+').next()?.parse().ok();
    Some((read(from)?, read(to)?))
}
