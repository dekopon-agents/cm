//! The config a release needs in the deploy repository. A card names it, with one line in its
//! file's body: `Deploy config: <branch>`. The deploy that brings the card takes the branch
//! along beside the pins, and the rollback of that deploy takes both back.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde::{Deserialize, Serialize};

use super::super::{Failed, Gh, GitRef, Node, Problem as Unwalked, Release, Reverted, paths};
use super::pins::Snapshot;
use super::{Hold, PART, Problem, Settings, pinned};
use crate::error::Error;
use crate::git::{self, Oid};

/// The start of the line that names a card's config.
const LINE: &str = "Deploy config:";

/// Full commits, in landing order, and any paths the operator must review.
#[derive(Default)]
pub(super) struct Config {
    pub commits: Vec<String>,
    pub review: BTreeSet<String>,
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
                .merged_card(prefix)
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
    fn fetch(folder: &Path, cancelled: &AtomicBool) -> Result<Self, Error> {
        let (root, folder) = git::folder(folder)?;
        let main = git::main_tip_until(&root, cancelled)?;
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
    snapshot: &Snapshot,
    pins: &BTreeSet<&str>,
) -> Result<Result<Config, Hold>, Problem> {
    let repo = &release.repository;
    let Some(folder) = &release.owner_cards else {
        tracing::info!(
            "cm run: deploy: {repo}: [release.{}] names no owner_cards folder, so no card of \
             {core} was read for the config it needs",
            release.name
        );
        return Ok(Ok(Config::default()));
    };
    let Snapshot { head: main, text } = snapshot;
    // The core version alone: another line that reads two ways does not matter here.
    let cores: Vec<String> = (s.lines.iter())
        .filter(|line| line.contains("{core}"))
        .cloned()
        .collect();
    let Some([Some(was), ..]) = pinned(&cores, text, None) else {
        return Ok(Err(Hold::Config(format!(
            "{} on {} at {main} has no one line that names the release it pins, so the cards \
             since then are not known",
            s.file, s.repository
        ))));
    };
    let was = format!("{}{was}", release.tag_prefix);
    let (from, to) = (source.tagged(&was)?, source.tagged(core)?);
    let mut nodes = BTreeMap::new();
    let line = match source.line(Some(&from.sha), release, &mut nodes, None) {
        Ok(line) => line,
        Err(Unwalked::Forge(failed)) => return Err(failed.into()),
        Err(why) => {
            return Ok(Err(Hold::Config(format!(
                "the cards since {was}, the release {} pins, are not known: {why}",
                s.file
            ))));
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
        None if ends.contains(&line.source.as_str()) => &[],
        None => {
            return Ok(Err(Hold::Config(format!(
                "the cards since {was}, the release {} pins, are not known: {core} is not above \
                 it on main's first-parent line",
                s.file
            ))));
        }
    };
    let cards = landed(
        brought.iter().filter_map(|commit| nodes.get(&commit.oid)),
        &release.card_prefix,
    );
    if cards.is_empty() {
        return Ok(Ok(Config::default()));
    }
    let files = match Files::fetch(folder, source.cancelled) {
        Ok(files) => files,
        Err(why) => {
            let cards: Vec<String> = cards.iter().map(Landed::to_string).collect();
            return Ok(Err(Hold::Config(format!(
                "the files of the cards {} cannot be read: {why}",
                cards.join(", ")
            ))));
        }
    };
    let (mut branches, mut waits) = (Vec::<(String, Oid)>::new(), Vec::new());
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
            } else if !branches.iter().any(|(had, _)| had == branch) {
                let name = percent_encoding::utf8_percent_encode(branch, PART);
                let path = format!("repos/{}/git/ref/heads/{name}", gh.repo);
                if let Some(reference) = gh.find::<GitRef>(&path)? {
                    let sha = Oid::parse(&reference.object.sha).map_err(Failed::Other)?;
                    branches.push((branch.to_owned(), sha));
                } else {
                    waits.push(format!(
                        "the card {card} names the config branch {branch}, and {} has none",
                        s.repository
                    ));
                }
            }
        }
    }
    let mut config = Config::default();
    let mut forbidden = Vec::new();
    for (branch, sha) in branches {
        // GitHub's three-dot comparison starts at the merge base. A rename
        // changes both paths, even when main now has the very same content.
        #[derive(Deserialize, Serialize)]
        struct Compared {
            files: Vec<paths::File>,
        }
        let sha = sha.as_str();
        let path = format!("repos/{}/compare/{main}...{sha}", gh.repo);
        let compared: Compared = gh.api(&path)?;
        if compared.files.len() >= 300 {
            config
                .review
                .insert("the file list may be incomplete (300 files)".into());
        }
        for file in compared.files.iter().flat_map(paths::File::names) {
            if pins.contains(file) {
                forbidden.push(format!(
                    "remove the change to pin file {file} from the config branch {branch}"
                ));
            } else if !s.config_free.iter().any(|prefix| file.starts_with(prefix)) {
                config.review.insert(file.to_owned());
            }
        }
        config.commits.push(sha.to_owned());
    }
    Ok(if !forbidden.is_empty() {
        waits.extend(forbidden);
        Err(Hold::Pin(waits.join("; ")))
    } else if waits.is_empty() {
        Ok(config)
    } else {
        Err(Hold::Config(waits.join("; ")))
    })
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
