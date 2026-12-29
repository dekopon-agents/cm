//! The config a release needs in the deploy repository. A card names it, with one line in its
//! file's body: `Deploy config: <branch>`. The deploy that brings the card takes the branch
//! along beside the pins, and the rollback of that deploy takes both back.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::super::{Failed, Gh, GitRef, Node, Problem as Unwalked, Release, Reverted, paths};
use super::super::{Unread, status};
use super::{PART, Problem, Settings, pinned};
use crate::error::Error;
use crate::git::{self, Oid};

/// The start of the line that names a card's config.
const LINE: &str = "Deploy config:";

/// What a deploy's branch takes beside its pin lines.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Carried {
    #[default]
    Nothing,
    /// The config branches of the release's cards, in the order the cards landed.
    Config(Vec<String>),
    /// A rollback's: the merge commit of the deploy that carried config. Its revert puts back
    /// the pins and the config.
    Revert(String),
}

impl Carried {
    /// The workflow's input for it; none when there is nothing.
    pub fn input(&self) -> Option<(&'static str, String)> {
        match self {
            Self::Nothing => None,
            Self::Config(branches) => Some((
                "config",
                serde_json::Value::from(branches.clone()).to_string(),
            )),
            Self::Revert(merge) => Some(("revert", merge.clone())),
        }
    }

    /// What the rollback of a deploy that carried this and merged as `merge` carries.
    pub fn back(&self, merge: &str) -> Self {
        match self {
            Self::Config(_) => Self::Revert(merge.to_owned()),
            Self::Nothing | Self::Revert(_) => Self::Nothing,
        }
    }
}

/// How a run that carried it is told; empty when there is nothing.
impl fmt::Display for Carried {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Nothing => Ok(()),
            Self::Config(branches) => write!(f, ", with the config of {}", branches.join(", ")),
            Self::Revert(merge) => write!(f, ", with the revert of {merge}"),
        }
    }
}

/// A card that landed on the release repository's `main`.
#[derive(Debug, PartialEq, Eq)]
struct Landed<'a> {
    /// As its branch names it, `<epoch>/<card>`. A direct landing gives the card alone.
    epoch: Option<&'a str>,
    card: &'a str,
}

impl fmt::Display for Landed<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.epoch {
            Some(epoch) => write!(f, "{epoch}/{}", self.card),
            None => f.write_str(self.card),
        }
    }
}

/// The cards `line` landed, oldest first, `line` being newest first. One that a later commit of
/// `line` reverted is left out; a revert above `line` is not in the release.
fn landed<'a>(line: impl Iterator<Item = &'a Node>, prefix: &str) -> Vec<Landed<'a>> {
    let mut reverted = Reverted::default();
    let mut cards: Vec<Landed<'_>> = line
        .filter(|node| reverted.stands(node))
        .filter_map(|node| {
            let named = node
                .merged()
                .find_map(|branch| branch.strip_prefix(prefix))
                .or_else(|| paths::landed(&node.message))?;
            Some(match named.rsplit_once('/') {
                Some((epoch, card)) => Landed {
                    epoch: Some(epoch),
                    card,
                },
                None => Landed {
                    epoch: None,
                    card: named,
                },
            })
        })
        .collect();
    cards.reverse();
    cards
}

/// The branches the card file `text` names, from its body: a line in the header says nothing.
fn named(text: &str) -> impl Iterator<Item = &str> {
    let body = text
        .strip_prefix("+++\n")
        .and_then(|rest| rest.split_once("\n+++"))
        .map_or(text, |(_, body)| body);
    body.lines()
        .filter_map(|line| line.strip_prefix(LINE))
        .map(str::trim)
}

/// The card files on their repository's `main`, fetched now.
struct Files {
    root: PathBuf,
    /// `owner_cards` from the checkout's root, with no `/` at its end.
    folder: String,
    main: Oid,
}

impl Files {
    fn fetch(folder: &Path) -> Result<Self, Error> {
        let (root, folder) = git::folder(folder)?;
        let main = git::main_tip(&root)?;
        Ok(Self {
            root,
            folder: folder.trim_end_matches('/').to_owned(),
            main,
        })
    }

    /// The text of `card`'s file: in the folder beside `owner_cards` that its epoch names, since
    /// a release can bring cards of more than one epoch, else in `owner_cards`.
    fn read(&self, card: &Landed<'_>) -> Result<String, String> {
        let mut folders = Vec::new();
        if let Some(epoch) = card.epoch {
            folders.push(match self.folder.rsplit_once('/') {
                Some((above, _)) => format!("{above}/{epoch}"),
                None => epoch.to_owned(),
            });
        }
        if !folders.contains(&self.folder) {
            folders.push(self.folder.clone());
        }
        let mut missed = Vec::new();
        for folder in folders {
            let path = format!("{folder}/{}.md", card.card);
            match git::revision(&self.root, path.trim_start_matches('/'), &self.main) {
                Ok(file) => return Ok(file.text),
                Err(why) => missed.push(why.to_string()),
            }
        }
        Err(missed.join("; "))
    }
}

/// The config the release `core` needs beside its pins: what the cards name that landed after
/// the release the pin file on `main` names, so a release that was never deployed leaves none
/// behind. The inner error is why the deploy must wait, each card it waits for named.
pub(super) fn collect(
    release: &Release,
    s: &Settings,
    source: &Gh<'_>,
    gh: &Gh<'_>,
    core: &str,
) -> Result<Result<Carried, String>, Problem> {
    let repo = &release.repository;
    let Some(folder) = &release.owner_cards else {
        tracing::info!(
            "cm run: deploy: {repo}: [release.{}] names no owner_cards folder, so no card of \
             {core} was read for the config it needs",
            release.name
        );
        return Ok(Ok(Carried::Nothing));
    };
    let (main, text);
    let (main, text) = if let super::Installation::Installed(pins) = &s.installation {
        (&pins.head, &pins.text)
    } else {
        main = gh.main()?;
        text = gh.file(&s.file, &main)?.unwrap_or_default();
        (&main, &text)
    };
    // The core version alone: another line that reads two ways does not matter here.
    let cores: Vec<String> = (s.lines.iter())
        .filter(|line| line.contains("{core}"))
        .cloned()
        .collect();
    let Some([Some(was), ..]) = pinned(&cores, text, None) else {
        return Ok(Err(format!(
            "{} on {} at {main} has no one line that names the release it pins, so the cards \
             since then are not known",
            s.file, s.repository
        )));
    };
    let was = format!("{}{was}", release.tag_prefix);
    let (from, to) = (source.tagged(&was)?, source.tagged(core)?);
    let mut nodes = BTreeMap::new();
    let line = match source.line(Some(&from.sha), release, &mut nodes, None) {
        Ok(line) => line,
        Err(Unwalked::Forge(failed)) => return Err(failed.into()),
        Err(why) => {
            return Ok(Err(format!(
                "the cards since {was}, the release {} pins, are not known: {why}",
                s.file
            )));
        }
    };
    // The release is cut from its tag's commit, or from the parent of that.
    let ends: Vec<&str> = std::iter::once(to.sha.as_str())
        .chain(to.parents.first().map(|parent| parent.sha.as_str()))
        .collect();
    let at = ends
        .iter()
        .find_map(|end| line.commits.iter().position(|commit| commit.oid == *end));
    let brought = match at {
        Some(at) => &line.commits[at..],
        None if line.source.as_deref().is_some_and(|s| ends.contains(&s)) => &[],
        None => {
            return Ok(Err(format!(
                "the cards since {was}, the release {} pins, are not known: {core} is not above \
                 it on main's first-parent line",
                s.file
            )));
        }
    };
    let cards = landed(
        brought.iter().filter_map(|commit| nodes.get(&commit.oid)),
        &release.card_prefix,
    );
    if cards.is_empty() {
        return Ok(Ok(Carried::Nothing));
    }
    let files = match Files::fetch(folder) {
        Ok(files) => files,
        Err(why) => {
            let cards: Vec<String> = cards.iter().map(Landed::to_string).collect();
            return Ok(Err(format!(
                "the files of the cards {} cannot be read: {why}",
                cards.join(", ")
            )));
        }
    };
    let (mut branches, mut waits) = (Vec::<String>::new(), Vec::new());
    for card in &cards {
        let text = match files.read(card) {
            Ok(text) => text,
            Err(why) => {
                waits.push(format!("the file of the card {card} cannot be read: {why}"));
                continue;
            }
        };
        for branch in named(&text) {
            if branch.is_empty() {
                waits.push(format!(
                    "the card {card} has a \"{LINE}\" line with no branch"
                ));
            } else if !gh.has_branch(branch)? {
                waits.push(format!(
                    "the card {card} names the config branch {branch}, and {} has none",
                    s.repository
                ));
            } else if !branches.iter().any(|had| had == branch) {
                branches.push(branch.to_owned());
            }
        }
    }
    if !waits.is_empty() {
        return Ok(Err(waits.join("; ")));
    }
    if branches.is_empty() {
        return Ok(Ok(Carried::Nothing));
    }
    Ok(Ok(Carried::Config(branches)))
}

impl Gh<'_> {
    /// Whether the repository has the branch `name`.
    fn has_branch(&self, name: &str) -> Result<bool, Unread> {
        let name = percent_encoding::utf8_percent_encode(name, PART);
        let path = format!("repos/{}/git/ref/heads/{name}", self.repo);
        match self.api::<GitRef>(&path) {
            Ok(_) => Ok(true),
            Err(Unread::Failed(Failed::Other(why))) if status(&why) == Some(404) => Ok(false),
            Err(unread) => Err(unread),
        }
    }

    /// The files the pull request `number` changes that `free` does not have, but for the pin
    /// file `pins`. A renamed file counts under both names.
    pub(super) fn outside(
        &self,
        number: u64,
        pins: &str,
        free: &[String],
    ) -> Result<Vec<String>, Failed> {
        let path = format!("repos/{}/pulls/{number}/files?per_page=100", self.repo);
        let changed: Vec<paths::File> = self.pages(&path)?;
        let outside: BTreeSet<&str> = changed
            .iter()
            .flat_map(paths::File::names)
            .filter(|name| *name != pins && !free.iter().any(|prefix| name.starts_with(prefix)))
            .collect();
        Ok(outside.into_iter().map(str::to_owned).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::{Nodes, Oid as Parent, Pull};
    use super::*;

    fn node(oid: &str, message: &str, branch: Option<&str>) -> Node {
        let pulls = branch.map(|branch| Pull {
            head_ref_name: branch.to_owned(),
            base_ref_name: "main".to_owned(),
            merge_commit: Some(Parent {
                oid: oid.to_owned(),
            }),
        });
        Node {
            oid: oid.to_owned(),
            message: message.to_owned(),
            parents: Nodes { nodes: Vec::new() },
            associated_pull_requests: Nodes {
                nodes: pulls.into_iter().collect(),
            },
        }
    }

    #[test]
    fn the_cards_of_a_line_are_its_card_branches_and_direct_landings_less_the_reverted() {
        let ids = ["a", "b", "c", "d", "e", "f"].map(|c| c.repeat(40));
        let direct = format!("Land\n\nCard: direct~ship~1\nReviewed head: {}", ids[0]);
        let revert = |oid: &str| format!("Revert it\n\nThis reverts commit {oid}.");
        // Newest first: c is reverted, and e is back, its revert reverted.
        let nodes = [
            node(&ids[0], &revert(&ids[1]), None),
            node(&ids[1], &revert(&ids[4]), None),
            node(&ids[3], &revert(&ids[2]), Some("bump/library")),
            node(&ids[2], "Merge", Some("card/demo/gone")),
            node(&ids[4], "Merge", Some("card/demo/back")),
            node(&ids[5], &direct, None),
        ];
        let cards: Vec<String> = landed(nodes.iter(), "card/")
            .iter()
            .map(Landed::to_string)
            .collect();
        assert_eq!(cards, ["direct", "demo/back"]);
        // A revert above the release's own commit is not in it.
        let cards = landed(nodes[3..].iter(), "card/");
        assert_eq!(cards.len(), 3);
        assert_eq!((cards[2].epoch, cards[2].card), (Some("demo"), "gone"));
    }

    #[test]
    fn a_card_names_config_on_a_line_of_its_own_in_its_body() {
        let card = "+++\ntitle = \"x\"\nDeploy config: header\n+++\n\nSay `Deploy config: prose`.\n\
                    Deploy config: config/one \nDeploy config:\n";
        assert_eq!(named(card).collect::<Vec<_>>(), ["config/one", ""]);
        assert_eq!(named("+++\n+++\nNothing.\n").count(), 0);
        assert_eq!(named("Deploy config: bare").collect::<Vec<_>>(), ["bare"]);
    }
}
