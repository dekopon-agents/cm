//! A why, checked before it is sent: its move agrees with the command's, it leaves the
//! `[provenance]` table to cm, and every commit and `path:line@commit` its evidence cites
//! resolves in a local checkout. Every problem is named together, and none is sent.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::api::types::MoveWord;
use crate::error::Error;
use crate::git;

/// A repository's local checkout, given as `<owner>/<name>=<folder>`.
#[derive(Clone, Debug)]
pub struct Checkout {
    repository: String,
    folder: PathBuf,
}

impl FromStr for Checkout {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text.split_once('=') {
            Some((repository, folder)) if repository_name(repository) && !folder.is_empty() => {
                Ok(Self {
                    repository: repository.to_owned(),
                    folder: PathBuf::from(folder),
                })
            }
            _ => Err(format!("{text:?} is not <owner>/<name>=<folder>")),
        }
    }
}

/// `<owner>/<name>`, each part letters, digits, `.`, `-` and `_`.
pub(crate) fn repository_name(text: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    };
    matches!(text.split_once('/'), Some((owner, name)) if part(owner) && part(name))
}

/// An abbreviated or full commit id: 7 to 64 hex digits.
fn commit_id(text: &str) -> bool {
    (7..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// What one piece of evidence cites that must resolve.
#[derive(Debug, PartialEq, Eq)]
enum Cite {
    Commit {
        repository: Option<String>,
        commit: String,
    },
    Lines {
        repository: Option<String>,
        path: String,
        first: u64,
        last: u64,
        commit: String,
    },
}

const COMMIT_FORM: &str = "a commit is cited as <sha> or <owner>/<name>@<sha>";
const PATH_FORM: &str = "a path is cited as [<owner>/<name>:]<path>:<line>[-<line>]@<sha>";

fn as_commit(cited: &str) -> Option<Cite> {
    if commit_id(cited) {
        return Some(Cite::Commit {
            repository: None,
            commit: cited.to_owned(),
        });
    }
    let (repository, commit) = cited.rsplit_once('@')?;
    (repository_name(repository) && commit_id(commit)).then(|| Cite::Commit {
        repository: Some(repository.to_owned()),
        commit: commit.to_owned(),
    })
}

fn as_lines(cited: &str) -> Option<Cite> {
    let (left, commit) = cited.rsplit_once('@')?;
    let (rest, range) = left.rsplit_once(':')?;
    let number = |n: &str| match n.bytes().all(|b| b.is_ascii_digit()) {
        true => n.parse::<u64>().ok(),
        false => None,
    };
    let (first, last) = match range.split_once('-') {
        Some((first, last)) => (number(first)?, number(last)?),
        None => (number(range)?, number(range)?),
    };
    let (repository, path) = match rest.split_once(':') {
        Some((repository, path)) if repository_name(repository) => {
            (Some(repository.to_owned()), path)
        }
        Some(_) => return None,
        None => (None, rest),
    };
    (commit_id(commit) && !path.is_empty()).then(|| Cite::Lines {
        repository,
        path: path.to_owned(),
        first,
        last,
        commit: commit.to_owned(),
    })
}

/// What `kind` and `ref` cite: a `commit` must be one, a `path` must be one, and any other
/// kind is checked as whichever it reads as without doubt: `path:line@commit`,
/// `<owner>/<name>@<sha>` or a full commit id. A shorter bare hex ref of another kind may be
/// a run's number or an event's, so it is left alone.
fn cite(kind: &str, cited: &str) -> Result<Option<Cite>, &'static str> {
    match kind {
        "commit" => as_commit(cited).map(Some).ok_or(COMMIT_FORM),
        "path" => as_lines(cited).map(Some).ok_or(PATH_FORM),
        _ => Ok(as_lines(cited).or_else(|| match as_commit(cited)? {
            Cite::Commit {
                repository: None,
                commit,
            } if !matches!(commit.len(), 40 | 64) => None,
            found => Some(found),
        })),
    }
}

/// Why a why was not sent.
#[derive(Debug)]
pub enum Problem {
    NotToml(String),
    MoveDiffers { written: String, given: MoveWord },
    HasProvenance,
    WrongCandidate { epoch: String, id: u64 },
    MissingPacket,
    Form { cited: String, form: &'static str },
    NoCheckout { cited: String, why: String },
    NoCommit { cited: String, why: String },
    NoFile { cited: String, why: String },
    NoLines { cited: String, lines: u64 },
    PacketChanged { read: String, now: String },
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotToml(why) => write!(f, "it is not TOML: {why}"),
            Self::MoveDiffers { written, given } => {
                write!(f, "its move is {written}, but the command takes {given}")
            }
            Self::WrongCandidate { epoch, id } => {
                write!(f, "[candidate] must name epoch {epoch} and id {id}")
            }
            Self::MissingPacket => f.write_str("packet must be a SHA-256"),
            Self::HasProvenance => {
                f.write_str("it has a provenance table: cm writes that, so leave it out")
            }
            Self::Form { cited, form } => write!(f, "{cited:?} does not read: {form}"),
            Self::NoCheckout { cited, why } => write!(f, "{cited:?} has no checkout: {why}"),
            Self::NoCommit { cited, why } => write!(f, "{cited:?} names no commit: {why}"),
            Self::NoFile { cited, why } => write!(f, "{cited:?} names no file: {why}"),
            Self::NoLines { cited, lines } => {
                write!(f, "{cited:?} names lines past the file's end at {lines}")
            }
            Self::PacketChanged { read, now } => write!(
                f,
                "the packet read was {read}, but it is {now} now: read the packet again, and \
                 decide on what it shows"
            ),
        }
    }
}

/// A why that passed every local check: its text, with `move` added when it had none, and
/// each citation with the full commit it resolved to.
#[derive(Debug)]
pub struct Checked {
    text: String,
    resolved: Vec<(String, String)>,
}

pub fn check(
    text: &str,
    word: MoveWord,
    here: &Path,
    checkouts: &[Checkout],
) -> Result<Checked, Error> {
    let table: toml::Table = toml::from_str(text)
        .map_err(|e| Error::Why(vec![Problem::NotToml(e.message().to_owned())]))?;
    let mut problems = Vec::new();
    let mut text = text.to_owned();
    match table.get("move") {
        None => text.insert_str(0, &format!("move = \"{word}\"\n")),
        Some(toml::Value::String(written)) if *written == word.to_string() => {}
        Some(written) => problems.push(Problem::MoveDiffers {
            written: written.to_string(),
            given: word,
        }),
    }
    if table.contains_key("provenance") {
        problems.push(Problem::HasProvenance);
    }
    let resolved = evidence(&table, here, checkouts, &mut problems);
    match problems.is_empty() {
        true => Ok(Checked { text, resolved }),
        false => Err(Error::Why(problems)),
    }
}

/// Both decisions use the same evidence. The API checks the rest of the why
/// (including references to its own cards and events).
pub(crate) fn evidence(
    table: &toml::Table,
    here: &Path,
    checkouts: &[Checkout],
    problems: &mut Vec<Problem>,
) -> Vec<(String, String)> {
    let evidence = table
        .get("evidence")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut resolved = Vec::new();
    for item in evidence {
        let (Some(kind), Some(cited)) = (
            item.get("kind").and_then(toml::Value::as_str),
            item.get("ref").and_then(toml::Value::as_str),
        ) else {
            // A piece without both is the API's to refuse, as `bad_why`.
            continue;
        };
        match cite(kind, cited) {
            Ok(Some(found)) => match resolve(&found, cited, here, checkouts) {
                Ok(full) => resolved.push((cited.to_owned(), full)),
                Err(problem) => problems.push(problem),
            },
            Ok(None) => {}
            Err(form) => problems.push(Problem::Form {
                cited: cited.to_owned(),
                form,
            }),
        }
    }
    resolved
}

/// The folder `repository` is checked out in: the one given for it, else `here` when it is
/// a checkout whose `origin` is that repository, or any checkout for a citation naming none.
pub(crate) fn folder(
    repository: Option<&str>,
    cited: &str,
    here: &Path,
    checkouts: &[Checkout],
) -> Result<PathBuf, Problem> {
    let none = |why: String| Problem::NoCheckout {
        cited: cited.to_owned(),
        why,
    };
    if let Some(given) = repository.and_then(|name| {
        checkouts
            .iter()
            .find(|c| c.repository.eq_ignore_ascii_case(name))
    }) {
        return top_of(&given.folder).map_err(none);
    }
    let top = git::git(here, &["rev-parse", "--show-toplevel"])
        .map_err(|e| none(format!("the current folder is in no checkout ({e})")))?;
    let Some(name) = repository else {
        return Ok(PathBuf::from(top));
    };
    let origin = git::git(here, &["remote", "get-url", "origin"]).map_err(|e| {
        none(format!(
            "the current folder has no origin to match ({e}): pass --checkout {name}=<folder>"
        ))
    })?;
    let origin = origin.trim_end_matches('/');
    let origin = origin
        .strip_suffix(".git")
        .unwrap_or(origin)
        .to_ascii_lowercase();
    let lower = name.to_ascii_lowercase();
    match origin.ends_with(&format!("/{lower}")) || origin.ends_with(&format!(":{lower}")) {
        true => Ok(PathBuf::from(top)),
        false => Err(none(format!(
            "the current folder's origin is not {name}: pass --checkout {name}=<folder>"
        ))),
    }
}

/// `folder` when it is a checkout's top: Git run in a folder inside another checkout would
/// resolve that checkout's commits as the named repository's.
fn top_of(folder: &Path) -> Result<PathBuf, String> {
    let shown = folder.display();
    let given = folder
        .canonicalize()
        .map_err(|e| format!("{shown} is no folder ({e})"))?;
    let top = git::git(&given, &["rev-parse", "--show-toplevel"])
        .map_err(|e| format!("{shown} is in no checkout ({e})"))?;
    let top = PathBuf::from(top)
        .canonicalize()
        .map_err(|e| format!("{shown}'s checkout is not readable ({e})"))?;
    match top == given {
        true => Ok(given),
        false => Err(format!(
            "{shown} is not a checkout's top folder: it is inside {}",
            top.display()
        )),
    }
}

/// The full commit `found` names, once it and any lines it names resolve.
fn resolve(
    found: &Cite,
    cited: &str,
    here: &Path,
    checkouts: &[Checkout],
) -> Result<String, Problem> {
    let (repository, commit) = match found {
        Cite::Commit { repository, commit }
        | Cite::Lines {
            repository, commit, ..
        } => (repository.as_deref(), commit),
    };
    let dir = folder(repository, cited, here, checkouts)?;
    let full = git::commit(&dir, commit).map_err(|e| Problem::NoCommit {
        cited: cited.to_owned(),
        why: e.to_string(),
    })?;
    if let Cite::Lines {
        path, first, last, ..
    } = found
    {
        let blob = format!("{full}:{path}");
        let bytes =
            git::bytes(&dir, &["cat-file", "blob", &blob]).map_err(|e| Problem::NoFile {
                cited: cited.to_owned(),
                why: e.to_string(),
            })?;
        let mut lines = bytes.iter().filter(|b| **b == b'\n').count() as u64;
        if bytes.last().is_some_and(|b| *b != b'\n') {
            lines += 1;
        }
        if *first == 0 || first > last || *last > lines {
            return Err(Problem::NoLines {
                cited: cited.to_owned(),
                lines,
            });
        }
    }
    Ok(full.to_string())
}

/// The model and effort the runner sets.
const MODEL: &str = "CM_MODEL";
const EFFORT: &str = "CM_EFFORT";

impl Checked {
    /// The why as sent: its text with cm's `[provenance]` table after it.
    pub fn with_provenance(&self, packet: &str) -> Result<String, Error> {
        self.provenance(packet, |name| std::env::var(name).ok())
    }

    fn provenance(
        &self,
        packet: &str,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<String, Error> {
        let mut provenance = toml::Table::new();
        let mut put = |key: &str, value: String| {
            provenance.insert(key.to_owned(), toml::Value::String(value));
        };
        put("cm", crate::CLI_VERSION.to_owned());
        for (key, name) in [("model", MODEL), ("effort", EFFORT)] {
            if let Some(value) = env(name).filter(|v| !v.is_empty()) {
                put(key, value);
            }
        }
        if let Some((name, session)) = crate::api::session(env) {
            put("session", session);
            put("session_from", name.to_owned());
        }
        put("packet_sha256", packet.to_owned());
        let resolved: toml::Table = self
            .resolved
            .iter()
            .map(|(cited, full)| (cited.clone(), toml::Value::String(full.clone())))
            .collect();
        provenance.insert("resolved".to_owned(), toml::Value::Table(resolved));
        let mut outer = toml::Table::new();
        outer.insert("provenance".to_owned(), toml::Value::Table(provenance));
        let table = toml::to_string(&outer).map_err(|e| Error::Input(e.to_string()))?;
        let mut sent = self.text.clone();
        if !sent.is_empty() && !sent.ends_with('\n') {
            sent.push('\n');
        }
        sent.push('\n');
        sent.push_str(&table);
        // The document as sent must still be one TOML document.
        toml::from_str::<toml::Table>(&sent)
            .map_err(|e| Error::Why(vec![Problem::NotToml(e.message().to_owned())]))?;
        Ok(sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citations_read_in_their_forms() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(
            cite("commit", &format!("o/r@{sha}")),
            Ok(Some(Cite::Commit {
                repository: Some("o/r".to_owned()),
                commit: sha.to_owned()
            }))
        );
        assert_eq!(
            cite("commit", "abc1234"),
            Ok(Some(Cite::Commit {
                repository: None,
                commit: "abc1234".to_owned()
            }))
        );
        assert_eq!(
            cite("path", "src/a.rs:3-9@abc1234"),
            Ok(Some(Cite::Lines {
                repository: None,
                path: "src/a.rs".to_owned(),
                first: 3,
                last: 9,
                commit: "abc1234".to_owned()
            }))
        );
        assert_eq!(
            cite("test", "o/r:tests/x.rs:12@abc1234"),
            Ok(Some(Cite::Lines {
                repository: Some("o/r".to_owned()),
                path: "tests/x.rs".to_owned(),
                first: 12,
                last: 12,
                commit: "abc1234".to_owned()
            }))
        );
        assert_eq!(cite("commit", "HEAD"), Err(COMMIT_FORM));
        assert_eq!(
            cite("commit", "https://example.invalid/c/abc1234"),
            Err(COMMIT_FORM)
        );
        assert_eq!(cite("path", "src/a.rs@abc1234"), Err(PATH_FORM));
        // Other kinds are checked when they read as a citation without doubt.
        assert_eq!(
            cite("test", &format!("o/r@{sha}")),
            Ok(Some(Cite::Commit {
                repository: Some("o/r".to_owned()),
                commit: sha.to_owned()
            }))
        );
        assert_eq!(
            cite("ci-run", sha),
            Ok(Some(Cite::Commit {
                repository: None,
                commit: sha.to_owned()
            }))
        );
        assert_eq!(cite("ci-run", "49523911465"), Ok(None));
        assert_eq!(cite("event", "41"), Ok(None));
        assert_eq!(cite("card", "cmrn:e:card/x@abc1234"), Ok(None));
        assert_eq!(cite("ruling", "ruling 297"), Ok(None));
    }

    #[test]
    fn provenance_names_model_effort_session_and_packet() {
        let checked = Checked {
            text: "move = \"drop\"\n[[alternatives]]\nmove = \"escalate\"".to_owned(),
            resolved: vec![("abc1234".to_owned(), "abc1234ff".to_owned())],
        };
        let sent = checked
            .provenance("feed", |name| match name {
                "CM_MODEL" => Some("opus".to_owned()),
                "CM_EFFORT" => Some("high".to_owned()),
                "CODEX_THREAD_ID" => Some("t-1".to_owned()),
                _ => None,
            })
            .unwrap();
        assert!(sent.starts_with(&checked.text), "{sent}");
        let doc: toml::Table = toml::from_str(&sent).unwrap();
        let p = &doc["provenance"];
        assert_eq!(p["model"].as_str(), Some("opus"));
        assert_eq!(p["effort"].as_str(), Some("high"));
        assert_eq!(p["session"].as_str(), Some("t-1"));
        assert_eq!(p["session_from"].as_str(), Some("CODEX_THREAD_ID"));
        assert_eq!(p["packet_sha256"].as_str(), Some("feed"));
        assert_eq!(p["resolved"]["abc1234"].as_str(), Some("abc1234ff"));
        // The last array of tables is untouched by the table after it.
        assert_eq!(doc["alternatives"].as_array().unwrap().len(), 1);

        for (claude, id, source) in [
            ("c-2", "c-2", "CLAUDE_CODE_SESSION_ID"),
            ("two words", "t-1", "CODEX_THREAD_ID"),
        ] {
            let sent = checked
                .provenance("feed", |name| match name {
                    "CLAUDE_CODE_SESSION_ID" => Some(claude.to_owned()),
                    "CODEX_THREAD_ID" => Some("t-1".to_owned()),
                    _ => None,
                })
                .unwrap();
            let doc: toml::Table = toml::from_str(&sent).unwrap();
            assert_eq!(doc["provenance"]["session"].as_str(), Some(id));
            assert_eq!(doc["provenance"]["session_from"].as_str(), Some(source));
        }
    }
}
