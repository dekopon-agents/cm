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
use crate::id::Id;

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
    Unknown(String),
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
struct Header {
    title: Option<String>,
    repo: Option<String>,
    #[serde(default)]
    classes: Vec<String>,
    #[serde(default)]
    relies_on: Vec<String>,
    adopt: Option<serde::de::IgnoredAny>,
}

impl Header {
    fn read(text: &str) -> Result<Self, String> {
        let mut lines = text.split_inclusive('\n');
        if lines.next().map(str::trim_end) != Some("+++") {
            return Err("it opens with no +++ header".to_owned());
        }
        let mut toml = String::new();
        for line in lines {
            if line.trim_end() == "+++" {
                return toml::from_str(&toml)
                    .map_err(|e: toml::de::Error| format!("its header: {}", e.message().trim()));
            }
            toml.push_str(line);
        }
        Err("its +++ header never closes".to_owned())
    }

    fn never(&self) -> bool {
        self.classes.iter().any(|c| NEVER.contains(&c.as_str()))
    }
}

/// A planned card of the lane as its view and its pinned file show it.
struct Planned<'a> {
    line: &'a types::CardLine,
    view: types::CardView,
    /// Its file at the commit its reference pins, with that commit's time.
    pinned: Result<(Header, i64), String>,
}

/// The neighbours of `card`, a card to be registered on `lane` from `text`, the file at
/// `path` in the checkout at `root`: each planned card of the lane, in the board's order,
/// that is in the same repository, never submitted, not moved ahead of an older card, not a
/// triage child or a takeover, not waiting on a bug card, relied on by no card, and not one
/// `card` relies on. None for a card of the `NEVER` classes, and none,
/// said on stderr, when `text` has no header to read its repository from.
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
        Err(why) => {
            // With no header there is no repository to compare: the check is skipped, saying why.
            eprintln!("{path}: {why}, so no planned card beside it was checked");
            return Ok(Vec::new());
        }
    };
    if own.never() {
        return Ok(Vec::new());
    }
    let relied: HashSet<&str> = own.relies_on.iter().map(|r| relied_card(r)).collect();
    let board = call!(read, get_board, epoch.as_str(), None)?;
    let waited: HashSet<&str> = board
        .cards
        .iter()
        .flat_map(|c| c.waits_on.iter().map(|w| w.card.as_str()))
        .collect();
    let folder = path.rsplit_once('/').map_or("", |(folder, _)| folder);
    let mut planned = Vec::new();
    for line in board.cards.iter().filter(|c| {
        c.lane == lane.as_str() && c.state == StateWord::Planned && c.card != card.as_str()
    }) {
        let view = call!(read, get_card, epoch.as_str(), line.card.as_str())?;
        let types::RoleView::WorkView(work) = &view.detail.role else {
            continue;
        };
        let pinned = pinned(root, folder, &line.card, &work.file.reference);
        planned.push(Planned { line, view, pinned });
    }
    let moved_ahead = |this: &Planned| {
        let Ok((_, at)) = this.pinned else {
            return false;
        };
        let seat = &this.view.detail.seat;
        planned.iter().any(|other| {
            let theirs = &other.view.detail.seat;
            matches!(other.pinned, Ok((_, older)) if older < at)
                && theirs.band == seat.band
                && theirs.position > seat.position
        })
    };
    let mut beside = Vec::new();
    for this in &planned {
        let line = this.line;
        let held = line.parent.is_some()
            || line.waits_on.iter().any(|w| w.card.contains("~bug~"))
            || waited.contains(line.card.as_str())
            || relied.contains(line.card.as_str())
            || this.view.detail.submissions > 0;
        let other = match &this.pinned {
            Ok((header, _)) => header.never() || header.adopt.is_some() || header.repo != own.repo,
            Err(_) => false,
        };
        if held || other || moved_ahead(this) {
            continue;
        }
        beside.push(Neighbour {
            card: line.card.clone(),
            file: match &this.pinned {
                Ok((header, _)) => Seen::Same {
                    title: header.title.clone(),
                },
                Err(why) => Seen::Unknown(why.clone()),
            },
            waits_on: line.waits_on.iter().map(|w| w.card.clone()).collect(),
        });
    }
    Ok(beside)
}

/// The file `<folder>/<card>.md` at the commit `reference` (`…@<commit>`) pins, read in the
/// checkout at `root`, with that commit's time; or why it could not be read.
fn pinned(root: &Path, folder: &str, card: &str, reference: &str) -> Result<(Header, i64), String> {
    let commit = reference
        .rsplit_once('@')
        .ok_or_else(|| format!("its file reference {reference} pins no commit"))
        .and_then(|(_, commit)| Oid::parse(commit))?;
    let path = match folder {
        "" => format!("{card}.md"),
        folder => format!("{folder}/{card}.md"),
    };
    let file = git::revision(root, &path, &commit).map_err(|e| e.to_string())?;
    let at = git::committed_at(root, &commit).map_err(|e| e.to_string())?;
    Ok((Header::read(&file.text)?, at))
}

/// The card a header's `relies_on` entry names: `cmrn:<epoch>:card/<card>@<commit>`, with or
/// without its epoch and commit, or the card's id alone.
fn relied_card(entry: &str) -> &str {
    let card = entry.rsplit_once("card/").map_or(entry, |(_, card)| card);
    card.split_once('@').map_or(card, |(card, _)| card)
}

#[cfg(test)]
mod tests {
    use super::{Header, relied_card};

    #[test]
    fn a_header_is_the_toml_between_its_plus_lines() {
        let header = Header::read(
            "+++\ntitle = \"T\"\nrepo = \"o/r\"\nclasses = [\"credential\"]\nadopt = \"x\"\n+++\nbody\n+++\n",
        )
        .unwrap();
        assert_eq!(header.title.as_deref(), Some("T"));
        assert_eq!(header.repo.as_deref(), Some("o/r"));
        assert!(header.never() && header.adopt.is_some());
        assert!(Header::read("one\n").is_err());
        assert!(Header::read("+++\ntitle = \"T\"\n").is_err());
        assert!(Header::read("+++\ntitle = \n+++\n").is_err());
    }

    #[test]
    fn a_relied_on_entry_names_its_card() {
        assert_eq!(relied_card("cmrn:demo:card/card-7@0123"), "card-7");
        assert_eq!(relied_card("cmrn:demo:card/card-7"), "card-7");
        assert_eq!(relied_card("card-7"), "card-7");
    }
}
