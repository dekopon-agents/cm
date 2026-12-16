//! What `card create` reads before it pushes or registers anything: the planned cards on the
//! new card's lane, in its repository, that a writer could fold it into. cm shows them; the
//! writer decides.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use serde::Deserialize;

use super::call;
use crate::api::{
    self, Client,
    types::{self, StateWord},
};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::{self, Id};

/// Cards with one of these classes are never checked and never listed.
const NEVER: [&str; 2] = ["owner-question", "credential"];

/// A card a writer could fold the new card into.
#[derive(Debug)]
pub struct Neighbour {
    pub card: String,
    pub file: Seen,
    /// The cards it waits on, as the board lists them.
    pub waits_on: Vec<String>,
}

/// A neighbour's file at its pinned commit.
#[derive(Debug)]
pub enum Seen {
    /// Read, naming the new card's repository, with its title if it has one.
    Same { title: Option<String> },
    /// Not read: its repository is unknown, and it counts as a neighbour.
    Unknown(Unread),
}

/// Why a planned card's file could not be read at the commit its reference pins.
#[derive(Debug)]
pub enum Unread {
    /// Its file reference pins no commit.
    NoPin { reference: String, why: String },
    /// The commit holds no such file, or Git could not read it.
    File(Error),
    /// The file is there, with no header to read.
    Header(Unheaded),
}

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPin { reference, why } => {
                write!(f, "its file reference {reference} pins no commit: {why}")
            }
            Self::File(error) => write!(f, "{error}"),
            Self::Header(why) => write!(f, "{why}"),
        }
    }
}

/// Why a card file's header could not be read.
#[derive(Debug)]
pub enum Unheaded {
    /// The file does not open with a `+++` line.
    Missing,
    /// No second `+++` line closes it.
    Unclosed,
    /// The TOML between them does not parse.
    Toml(toml::de::Error),
}

impl fmt::Display for Unheaded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("it opens with no +++ header"),
            Self::Unclosed => f.write_str("its +++ header never closes"),
            Self::Toml(error) => write!(f, "its header: {}", error.message().trim()),
        }
    }
}

impl fmt::Display for Neighbour {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.file {
            Seen::Same { title } => write!(
                f,
                "{}: {}",
                self.card,
                title.as_deref().unwrap_or("(no title)")
            )?,
            Seen::Unknown(why) => write!(f, "{}: repository unknown ({why})", self.card)?,
        }
        match self.waits_on.is_empty() {
            true => Ok(()),
            false => write!(f, "; waits on {}", self.waits_on.join(" ")),
        }
    }
}

/// A card file's header, as far as the check reads it: the TOML between its opening `+++`
/// line and the next.
#[derive(Deserialize)]
pub(crate) struct Header {
    pub(crate) title: Option<String>,
    pub(crate) repo: Option<String>,
    #[serde(default)]
    pub(crate) classes: Vec<String>,
    #[serde(default)]
    relies_on: Vec<String>,
    adopt: Option<serde::de::IgnoredAny>,
}

impl Header {
    pub(crate) fn read(text: &str) -> Result<Self, Unheaded> {
        let mut lines = text.split_inclusive('\n');
        if lines.next().map(str::trim_end) != Some("+++") {
            return Err(Unheaded::Missing);
        }
        let mut toml = String::new();
        for line in lines {
            if line.trim_end() == "+++" {
                return toml::from_str(&toml).map_err(Unheaded::Toml);
            }
            toml.push_str(line);
        }
        Err(Unheaded::Unclosed)
    }

    fn never(&self) -> bool {
        self.classes
            .iter()
            .any(|c| NEVER.iter().any(|never| c.eq_ignore_ascii_case(never)))
    }

    /// Whether the two name one repository, as GitHub compares owner and name: without regard
    /// to ASCII case.
    fn same_repo(&self, other: &Self) -> bool {
        match (&self.repo, &other.repo) {
            (Some(one), Some(other)) => one.eq_ignore_ascii_case(other),
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        }
    }
}

/// A planned card of the lane as its view and its pinned file show it.
struct Planned<'a> {
    line: &'a types::CardLine,
    view: types::CardView,
    /// When the commit its reference pins was made, read apart from its file.
    at: Result<i64, Unread>,
    /// Its file at that commit.
    file: Result<Header, Unread>,
}

/// The neighbours of `card`, a card to be registered on `lane` from `text`, the file at
/// `path` in the checkout at `root`: each planned card of the lane, in the board's order,
/// that is in the same repository, never submitted, not moved ahead of an older card, not a
/// triage child or a takeover, not waiting on a bug card, relied on by no card, and not one
/// `card` relies on. Ids, lanes and repositories are compared without regard to ASCII case,
/// as the API and GitHub compare them. None for a card of the `NEVER` classes, and none, said
/// on stderr, when `text` has no header to read its repository from; a header that is there
/// but can't be read is refused.
pub async fn neighbours(
    epoch: &Id,
    read: &Client,
    card: &Id,
    lane: &Id,
    root: &Path,
    path: &str,
    text: &str,
) -> Result<Vec<Neighbour>, Error> {
    let own = match Header::read(text) {
        Ok(own) => own,
        Err(Unheaded::Missing) => {
            // With no header there is no repository to compare: the check is skipped, saying why.
            eprintln!(
                "{path}: {}, so no planned card beside it was checked",
                Unheaded::Missing
            );
            return Ok(Vec::new());
        }
        Err(why) => {
            return Err(Error::Input(format!(
                "{path}: {why}, so its repository can't be read: nothing was pushed or registered"
            )));
        }
    };
    if own.never() {
        return Ok(Vec::new());
    }
    let relied: HashSet<String> = own
        .relies_on
        .iter()
        .filter_map(|r| relied_on(r, epoch))
        .map(str::to_ascii_lowercase)
        .collect();
    let board = call!(read, get_board, epoch.as_str(), None)?;
    let waited: HashSet<String> = board
        .cards
        .iter()
        .flat_map(|c| c.waits_on.iter().map(|w| w.card.to_ascii_lowercase()))
        .collect();
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    let mut planned = Vec::new();
    for line in board.cards.iter().filter(|c| {
        id::same(&c.lane, lane.as_str())
            && c.state == StateWord::Planned
            && !id::same(&c.card, card.as_str())
    }) {
        let view = call!(read, get_card, epoch.as_str(), line.card.as_str())?;
        let types::RoleView::WorkView(work) = &view.detail.role else {
            continue;
        };
        let (at, file) = pinned(root, folder, &line.card, &work.file.reference);
        planned.push(Planned {
            line,
            view,
            at,
            file,
        });
    }
    let moved_ahead = |this: &Planned| {
        let Ok(at) = this.at else {
            return false;
        };
        let seat = &this.view.detail.seat;
        planned.iter().any(|other| {
            let theirs = &other.view.detail.seat;
            matches!(other.at, Ok(older) if older < at)
                && theirs.band == seat.band
                && theirs.position > seat.position
        })
    };
    let keep: Vec<bool> = planned
        .iter()
        .map(|this| {
            let line = this.line;
            let held = line.parent.is_some()
                || line
                    .waits_on
                    .iter()
                    .any(|w| w.card.to_ascii_lowercase().contains("~bug~"))
                || waited.contains(&line.card.to_ascii_lowercase())
                || relied.contains(&line.card.to_ascii_lowercase())
                // The view is read after the board: a card claimed since is no longer planned.
                || this.view.line.state != StateWord::Planned
                || this.view.detail.submissions > 0;
            let other = match &this.file {
                Ok(header) => header.never() || header.adopt.is_some() || !header.same_repo(&own),
                Err(_) => false,
            };
            !(held || other || moved_ahead(this))
        })
        .collect();
    let beside = planned
        .into_iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .map(|(this, _)| Neighbour {
            card: this.line.card.clone(),
            file: match this.file {
                Ok(header) => Seen::Same {
                    title: header.title,
                },
                Err(why) => Seen::Unknown(why),
            },
            waits_on: this.line.waits_on.iter().map(|w| w.card.clone()).collect(),
        })
        .collect();
    Ok(beside)
}
/// The time of the commit `reference` (`…@<commit>`) pins, and the file `<folder>/<card>.md`
/// at it, each read apart in the checkout at `root`, or why it could not be.
fn pinned(
    root: &Path,
    folder: &str,
    card: &str,
    reference: &str,
) -> (Result<i64, Unread>, Result<Header, Unread>) {
    let commit = match reference.rsplit_once('@') {
        None => Err("it has no @".to_owned()),
        Some((_, commit)) => Oid::parse(commit),
    };
    let commit = match commit {
        Ok(commit) => commit,
        Err(why) => {
            let unpinned = || Unread::NoPin {
                reference: reference.to_owned(),
                why: why.clone(),
            };
            return (Err(unpinned()), Err(unpinned()));
        }
    };
    let path = match folder {
        "" => format!("{card}.md"),
        folder => format!("{folder}/{card}.md"),
    };
    let at = git::committed_at(root, &commit).map_err(Unread::File);
    let file = git::revision(root, &path, &commit)
        .map_err(Unread::File)
        .and_then(|file| Header::read(&file.text).map_err(Unread::Header));
    (at, file)
}

/// The card a header's `relies_on` entry names, when it is in `epoch`:
/// `cmrn:<epoch>:card/<card>@<commit>`, with or without its commit, or `card/<card>` or the
/// card's id alone, which are in the new card's epoch. None for a card of another epoch.
fn relied_on<'a>(entry: &'a str, epoch: &Id) -> Option<&'a str> {
    let card = match entry.strip_prefix("cmrn:") {
        Some(rest) => {
            let (in_epoch, card) = rest.split_once(":card/")?;
            id::same(in_epoch, epoch.as_str()).then_some(card)?
        }
        None => entry.strip_prefix("card/").unwrap_or(entry),
    };
    Some(card.split_once('@').map_or(card, |(card, _)| card))
}

#[cfg(test)]
mod tests {
    use super::{Header, Unheaded, relied_on};
    use crate::id::Id;

    #[test]
    fn a_header_is_the_toml_between_its_plus_lines() {
        let header = Header::read(
            "+++\ntitle = \"T\"\nrepo = \"o/r\"\nclasses = [\"Credential\"]\nadopt = \"x\"\n+++\nbody\n+++\n",
        )
        .unwrap();
        assert_eq!(header.title.as_deref(), Some("T"));
        assert_eq!(header.repo.as_deref(), Some("o/r"));
        assert!(header.never() && header.adopt.is_some());
        assert!(matches!(Header::read("one\n"), Err(Unheaded::Missing)));
        assert!(matches!(
            Header::read("+++\ntitle = \"T\"\n"),
            Err(Unheaded::Unclosed)
        ));
        assert!(matches!(
            Header::read("+++\ntitle = \n+++\n"),
            Err(Unheaded::Toml(_))
        ));
    }

    #[test]
    fn repositories_compare_without_case() {
        let read = |repo: &str| Header::read(&format!("+++\nrepo = \"{repo}\"\n+++\n")).unwrap();
        assert!(read("Owner/Repo").same_repo(&read("owner/repo")));
        assert!(!read("owner/repo").same_repo(&read("owner/other")));
    }

    #[test]
    fn a_relied_on_entry_names_its_card_in_its_epoch() {
        let demo: Id = "demo".parse().unwrap();
        assert_eq!(
            relied_on("cmrn:demo:card/card-7@0123", &demo),
            Some("card-7")
        );
        assert_eq!(relied_on("cmrn:DEMO:card/card-7", &demo), Some("card-7"));
        assert_eq!(relied_on("card/card-7", &demo), Some("card-7"));
        assert_eq!(relied_on("card-7", &demo), Some("card-7"));
        assert_eq!(relied_on("cmrn:prior:card/card-7@0123", &demo), None);
    }
}
