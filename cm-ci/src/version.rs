//! The version of a release of `cm`, which `main` does not carry: a commit on top of the
//! released one that changes only the version in `Cargo.toml` and `Cargo.lock`, and the check
//! that a tag is on such a commit or on `main` itself.

use std::ffi::OsStr;
use std::fmt;

use crate::git::{Failure, Git};

const MAIN: &str = "origin/main";
const MANIFEST: &str = "Cargo.toml";
const LOCK: &str = "Cargo.lock";
const TAG: &str = "cm-";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64);

impl Version {
    /// Whether only the patch number went up since `older`. A 0.0.z has no patches: each may
    /// break what the one before it did.
    pub fn is_patch_of(self, older: Self) -> bool {
        (self.0, self.1) == (older.0, older.1) && (self.0, self.1) != (0, 0) && self.2 > older.2
    }
}

impl std::str::FromStr for Version {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        let number = |part: &str| {
            let digits = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            // `01` is no version Cargo takes.
            let plain = part == "0" || !part.starts_with('0');
            (digits && plain).then(|| part.parse().ok()).flatten()
        };
        let parts: Option<Vec<u64>> = text.split('.').map(number).collect();
        match parts.as_deref() {
            Some(&[major, minor, patch]) => Ok(Self(major, minor, patch)),
            _ => Err(format!("{text:?} is not a version, X.Y.Z")),
        }
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

/// Why there is no release from what was given.
#[derive(Debug)]
pub enum Refusal {
    Git(Failure),
    NotASha(String),
    OffMain(String),
    /// The file at the commit does not say cm's version where it is looked for.
    Unsaid {
        commit: String,
        file: &'static str,
    },
    Below {
        version: Version,
        declared: Version,
    },
    /// The commit made is not the one the preview showed.
    Another {
        made: String,
        expected: String,
    },
    NotATag(String),
    Mismatch {
        tag: String,
        declared: Version,
    },
    /// Neither on `main` nor one commit on top of it.
    Parents {
        commit: String,
        parents: Vec<String>,
    },
    /// A commit on top of `main` changes another file.
    Changes {
        commit: String,
        files: Vec<String>,
    },
    DifferentTree(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Git(failure) => write!(f, "{failure}"),
            Self::NotASha(text) => write!(f, "{text:?} is not a full commit SHA"),
            Self::OffMain(sha) => write!(f, "{sha} is not on {MAIN}"),
            Self::Unsaid { commit, file } => {
                write!(f, "{file} at {commit} does not say cm's version as X.Y.Z")
            }
            Self::Below { version, declared } => write!(
                f,
                "version {version} is below {declared}, which {MANIFEST} already says"
            ),
            Self::Another { made, expected } => write!(
                f,
                "the version commit is {made}, not {expected}: publish the commit of a new preview"
            ),
            Self::NotATag(tag) => write!(f, "tag {tag:?} is not {TAG}<major>.<minor>.<patch>"),
            Self::Mismatch { tag, declared } => {
                write!(f, "tag {tag} does not match {MANIFEST} version {declared}")
            }
            Self::Parents { commit, parents } => write!(
                f,
                "{commit} is not on {MAIN}, and its parents ({}) are not one commit that is",
                parents.join(" ")
            ),
            Self::Changes { commit, files } => write!(
                f,
                "{commit} is not on {MAIN} and changes more than the version: {}",
                files.join(", ")
            ),
            Self::DifferentTree(parent) => write!(
                f,
                "the tag's tree differs from the version-only change to {parent}"
            ),
        }
    }
}

impl From<Failure> for Refusal {
    fn from(failure: Failure) -> Self {
        Self::Git(failure)
    }
}

/// `text` with the version of `[package]` in `Cargo.toml` replaced, and the one it had.
fn manifest(text: &str, version: Option<Version>) -> Option<(Version, String)> {
    let mut package = false;
    let at = |line: &str| {
        if line.starts_with('[') {
            package = line.trim_end() == "[package]";
        }
        package && line.starts_with("version = ")
    };
    replace(text, version, at)
}

/// `text` with the version of the workspace's own `cm` in `Cargo.lock` replaced, and the one
/// it had.
fn lock(text: &str, version: Option<Version>) -> Option<(Version, String)> {
    let mut named = false;
    let at = |line: &str| {
        let version = named && line.starts_with("version = ");
        named = line.trim_end() == "name = \"cm\"";
        version
    };
    replace(text, version, at)
}

/// Replaces the version on the first line `at` picks, or only reads it.
fn replace(
    text: &str,
    version: Option<Version>,
    mut at: impl FnMut(&str) -> bool,
) -> Option<(Version, String)> {
    let start = text
        .split_inclusive('\n')
        .scan(0, |next, line| {
            let start = *next;
            *next += line.len();
            Some((start, line))
        })
        .find_map(|(start, line)| at(line).then_some(start))?;
    let quoted = start + "version = \"".len();
    let length = text.get(quoted..)?.find('"')?;
    let had: Version = text[quoted..quoted + length].parse().ok()?;
    let version = version.unwrap_or(had);
    let (before, after) = (&text[..quoted], &text[quoted + length..]);
    Some((had, format!("{before}{version}{after}")))
}

type Edit = fn(&str, Option<Version>) -> Option<(Version, String)>;

/// What `edit` reads from `file` at `commit`.
fn read(
    git: &Git,
    commit: &str,
    file: &'static str,
    edit: Edit,
    version: Option<Version>,
) -> Result<(Version, String), Refusal> {
    let text = git.text(&["show", &format!("{commit}:{file}")])?;
    edit(&text, version).ok_or_else(|| Refusal::Unsaid {
        commit: commit.to_owned(),
        file,
    })
}

fn sha(text: &str) -> Result<(), Refusal> {
    let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    if text.len() == 40 && text.bytes().all(hex) {
        Ok(())
    } else {
        Err(Refusal::NotASha(text.to_owned()))
    }
}

/// The commit a release of `source` as `version` tags: `source` itself when it already says
/// so, else one commit on top of it that says it. The commit is made in this checkout and
/// pushed nowhere. All of it follows from `source` and `version`, so it is the same again.
pub fn commit(
    git: &Git,
    source: &str,
    version: Version,
    expected: Option<&str>,
) -> Result<String, Refusal> {
    sha(source)?;
    if !git.on(source, MAIN)? {
        return Err(Refusal::OffMain(source.to_owned()));
    }
    let made = match version_tree(git, source, version)? {
        None => source.to_owned(),
        Some(tree) => on_top(git, source, version, &tree)?,
    };
    match expected {
        Some(expected) if expected != made => Err(Refusal::Another {
            made,
            expected: expected.to_owned(),
        }),
        _ => Ok(made),
    }
}

/// The tree a version commit would have, or no new tree when the version already matches.
fn version_tree(git: &Git, source: &str, version: Version) -> Result<Option<String>, Refusal> {
    let (declared, said) = read(git, source, MANIFEST, manifest, Some(version))?;
    if version < declared {
        return Err(Refusal::Below { version, declared });
    }
    if version == declared {
        return Ok(None);
    }
    let (_, locked) = read(git, source, LOCK, lock, Some(version))?;
    let files = [(MANIFEST, said), (LOCK, locked)];
    let mut tree = String::new();
    for entry in git.text(&["ls-tree", "-z", source])?.split_terminator('\0') {
        let (kind, name) = entry.split_once('\t').unwrap_or((entry, ""));
        match files.iter().find(|(file, _)| *file == name) {
            Some((_, text)) => {
                let blob = git.write(&["hash-object", "-w", "--stdin"], &[], text)?;
                let mode = kind.split(' ').next().unwrap_or("100644");
                tree.push_str(&format!("{mode} blob {blob}\t{name}\0"));
            }
            None => tree.push_str(&format!("{entry}\0")),
        }
    }
    Ok(Some(git.write(&["mktree", "-z"], &[], &tree)?))
}

fn on_top(git: &Git, source: &str, version: Version, tree: &str) -> Result<String, Refusal> {
    let who = git.text(&[
        "show",
        "--no-patch",
        "--date=raw",
        "--format=%an%x00%ae%x00%ad%x00%cd",
        source,
    ])?;
    let who: Vec<&str> = who.trim_end_matches('\n').split('\0').collect();
    let part = |i: usize| who.get(i).copied().unwrap_or_default();
    // `@` marks seconds since 1970, however few digits they have.
    let (authored, committed) = (format!("@{}", part(2)), format!("@{}", part(3)));
    let env: [(&str, &OsStr); 6] = [
        ("GIT_AUTHOR_NAME", part(0).as_ref()),
        ("GIT_AUTHOR_EMAIL", part(1).as_ref()),
        ("GIT_AUTHOR_DATE", authored.as_ref()),
        ("GIT_COMMITTER_NAME", part(0).as_ref()),
        ("GIT_COMMITTER_EMAIL", part(1).as_ref()),
        ("GIT_COMMITTER_DATE", committed.as_ref()),
    ];
    let message = format!(
        "Release cm {version}\n\n{source} with its version. main does not carry this commit.\n"
    );
    // The checkout's settings must not change the commit.
    let args = [
        "-c",
        "i18n.commitEncoding=UTF-8",
        "commit-tree",
        tree,
        "-p",
        source,
    ];
    Ok(git.write(&args, &env, &message)?)
}

pub struct Tag<'a> {
    pub version: Version,
    commit: &'a str,
    placement: Placement,
}

enum Placement {
    Main,
    Above(String),
}

impl Tag<'_> {
    /// Passing the tag check allows edits anywhere in the two Cargo files. Only the exact
    /// tree version-commit would make can borrow the parent's checks.
    pub fn source(&self, git: &Git) -> Result<&str, Refusal> {
        let Placement::Above(parent) = &self.placement else {
            sha(self.commit)?;
            return Ok(self.commit);
        };
        let tree = |at: &str| git.text(&["rev-parse", &format!("{at}^{{tree}}")]);
        let expected = match version_tree(git, parent, self.version)? {
            Some(tree) => tree,
            None => tree(parent)?.trim().to_owned(),
        };
        if tree(self.commit)?.trim() != expected {
            return Err(Refusal::DifferentTree(parent.clone()));
        }
        Ok(parent)
    }
}

/// The version and placement of a release tag, or every reason against it.
pub fn check<'a>(git: &Git, tag: &str, commit: &'a str) -> Result<Tag<'a>, Vec<Refusal>> {
    let tagged: Option<Version> = tag.strip_prefix(TAG).and_then(|text| text.parse().ok());
    let mut refused = Vec::new();
    match (tagged, read(git, commit, MANIFEST, manifest, None)) {
        (_, Err(refusal)) => refused.push(refusal),
        (None, Ok(_)) => refused.push(Refusal::NotATag(tag.to_owned())),
        (Some(version), Ok((declared, _))) if version != declared => {
            refused.push(Refusal::Mismatch {
                tag: tag.to_owned(),
                declared,
            });
        }
        (Some(_), Ok(_)) => {}
    }
    match (tagged, placed(git, commit)) {
        (Some(version), Ok(placement)) if refused.is_empty() => Ok(Tag {
            version,
            commit,
            placement,
        }),
        (_, placement) => {
            refused.extend(placement.err());
            Err(refused)
        }
    }
}

/// Whether `commit` is on `main`, or changes only the two Cargo files on top of one that is.
fn placed(git: &Git, commit: &str) -> Result<Placement, Refusal> {
    if git.on(commit, MAIN)? {
        return Ok(Placement::Main);
    }
    let line = git.text(&["rev-list", "--parents", "--max-count=1", commit])?;
    let parents: Vec<&str> = line.split_whitespace().skip(1).collect();
    let parent = match parents.as_slice() {
        [parent] if git.on(parent, MAIN)? => *parent,
        _ => {
            return Err(Refusal::Parents {
                commit: commit.to_owned(),
                parents: parents.into_iter().map(str::to_owned).collect(),
            });
        }
    };
    let changed = git.text(&[
        "diff-tree",
        "-r",
        "-z",
        "--no-renames",
        "--name-only",
        parent,
        commit,
    ])?;
    let files: Vec<String> = changed
        .split_terminator('\0')
        .filter(|file| ![MANIFEST, LOCK].contains(file))
        .map(str::to_owned)
        .collect();
    if files.is_empty() {
        Ok(Placement::Above(parent.to_owned()))
    } else {
        Err(Refusal::Changes {
            commit: commit.to_owned(),
            files,
        })
    }
}
