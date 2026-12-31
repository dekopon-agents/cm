//! Which commits on `main` count toward a release: a landed card's, and, for a row with
//! `paths`, only one that changes a file they select.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{Commit, Failed, Gh, forge};
use crate::line;

/// `paths` in the settings: path prefixes, each with a leading `!` to exclude it. A file is
/// selected when a prefix has it, or there are only exclusions, and no exclusion has it.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub(super) struct Paths(Vec<String>);

impl TryFrom<Vec<String>> for Paths {
    type Error = &'static str;

    fn try_from(entries: Vec<String>) -> Result<Self, Self::Error> {
        // An empty prefix has every file: "!" alone would never release anything.
        if entries.is_empty() || entries.iter().any(|e| matches!(e.as_str(), "" | "!")) {
            return Err("paths takes path prefixes, such as \"src/\" or \"!docs/\", none empty");
        }
        Ok(Self(entries))
    }
}

impl From<Paths> for Vec<String> {
    fn from(paths: Paths) -> Self {
        paths.0
    }
}

impl Paths {
    fn select(&self, file: &str) -> bool {
        let (not, only): (Vec<&str>, Vec<&str>) = self
            .0
            .iter()
            .map(String::as_str)
            .partition(|e| e.starts_with('!'));
        (only.is_empty() || only.iter().any(|prefix| file.starts_with(prefix)))
            && !not.iter().any(|entry| file.starts_with(&entry[1..]))
    }

    fn touches(&self, pages: &[Changed]) -> bool {
        pages
            .iter()
            .flat_map(|page| &page.files)
            .flatten()
            .any(|f| f.names().any(|name| self.select(name)))
    }

    pub(super) async fn changed(&self, gh: &Gh<'_>, oid: &str) -> Result<bool, Failed> {
        let path = gh.files_path(oid);
        let pages: Vec<Changed> = forge::query(&["api", &path, "--paginate", "--slurp"]).await?;
        if pages.is_empty() || pages.iter().any(|page| page.files.is_none()) {
            return Err(Failed::Other(format!("missing file list for {oid}")));
        }
        Ok(self.touches(&pages))
    }
}

impl Gh<'_> {
    fn files_path(&self, oid: &str) -> String {
        format!("repos/{}/commits/{oid}?per_page=100", self.repo)
    }
}

/// Whether each commit read since the newest release changes a selected file. `release.json`
/// keeps it, so a commit's files are read once; other `paths` read them again.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Touched {
    paths: Paths,
    commits: BTreeMap<String, bool>,
}

/// What a release of `paths` is cut from.
pub(super) struct Selected {
    /// The cards whose commit changes a selected file.
    pub cards: usize,
    /// The newest commit that changes one, and those above it on `main`, oldest first.
    pub from: Vec<String>,
}

#[derive(Deserialize, Serialize)]
struct Changed {
    files: Option<Vec<File>>,
}

/// A file a commit or a pull request changes.
#[derive(Deserialize, Serialize)]
pub(super) struct File {
    filename: String,
    /// Where a renamed file was.
    previous_filename: Option<String>,
}

impl File {
    /// Its name, and the one it had before when it was renamed.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        [Some(&self.filename), self.previous_filename.as_ref()]
            .into_iter()
            .flatten()
            .map(String::as_str)
    }
}

impl Touched {
    /// What was kept under the same `paths`, for the commits still on the line.
    pub fn kept(was: Option<Self>, paths: &Paths, line: &[Commit]) -> Self {
        let mut commits = match was {
            Some(was) if was.paths == *paths => was.commits,
            _ => BTreeMap::new(),
        };
        let line: BTreeSet<&str> = line.iter().map(|c| c.oid.as_str()).collect();
        commits.retain(|oid, _| line.contains(oid.as_str()));
        Self {
            paths: paths.clone(),
            commits,
        }
    }

    pub fn len(&self) -> usize {
        self.commits.len()
    }

    fn read(&mut self, gh: &Gh, oid: &str) -> Result<bool, Failed> {
        if let Some(touches) = self.commits.get(oid) {
            return Ok(*touches);
        }
        let pages: Vec<Changed> = gh.slurp(&gh.files_path(oid))?;
        let touches = self.paths.touches(&pages);
        self.commits.insert(oid.to_owned(), touches);
        Ok(touches)
    }

    /// Reads down `line`, newest first: every commit until the newest selected one, then only
    /// the cards'.
    pub fn select(&mut self, gh: &Gh, line: &[Commit]) -> Result<Selected, Failed> {
        let mut selected = Selected {
            cards: 0,
            from: Vec::new(),
        };
        let mut found = false;
        for commit in line {
            if !found {
                selected.from.push(commit.oid.clone());
            }
            if (commit.card || !found) && self.read(gh, &commit.oid)? {
                found = true;
                selected.cards += usize::from(commit.card);
            }
        }
        if !found {
            selected.from.clear();
        }
        selected.from.reverse();
        Ok(selected)
    }
}

/// The lines under a commit message's title.
pub(super) fn body(message: &str) -> impl Iterator<Item = &str> {
    message.lines().skip(1).map(str::trim_end)
}

/// The commit id `text` starts with.
fn id(text: &str) -> Option<&str> {
    let id = text.get(..40)?;
    let hex = |b| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    (id.bytes().all(hex) && !text[40..].starts_with(|c: char| c.is_ascii_alphanumeric()))
        .then_some(id)
}

/// The card ship landed with this commit directly: it names its gate on the card, as
/// `<card>~ship~N`, and the reviewed head on lines of its body. None for any other commit.
pub(super) fn landed(message: &str) -> Option<&str> {
    let reviewed = body(message).any(|line| {
        line.strip_prefix("Reviewed head: ")
            .is_some_and(|head| head.len() == 40 && id(head).is_some())
    });
    let gate = body(message)
        .filter_map(|line| line.strip_prefix("Card: "))
        .find(|card| reviewed && !card.is_empty())?;
    // The card as the line spells it: `subject` lowers its case, and a file's name keeps it.
    Some(line::subject(gate, "ship").map_or(gate, |card| &gate[..card.len()]))
}

/// The commits this one reverts, as ship and Git both write it.
pub(super) fn reverts(message: &str) -> impl Iterator<Item = &str> {
    body(message).filter_map(|line| id(line.strip_prefix("This reverts commit ")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(entries: &[&str]) -> Result<Paths, &'static str> {
        entries
            .iter()
            .map(|e| (*e).to_owned())
            .collect::<Vec<_>>()
            .try_into()
    }

    #[test]
    fn a_file_is_selected_by_a_prefix_unless_an_exclusion_has_it() {
        for (entries, file, selected) in [
            (&["!tool/"][..], "src/main.rs", true),
            (&["!tool/"], "tool/main.rs", false),
            (&["!tool/"], "toolbox", true),
            (&["tool/"], "tool/main.rs", true),
            (&["tool/"], "src/main.rs", false),
            (&["tool/", "!tool/docs/"], "tool/docs/a.md", false),
            (&["!tool/docs/", "tool/"], "tool/docs/a.md", false),
            (&["tool/", "!tool/docs/"], "tool/a.rs", true),
        ] {
            let read = paths(entries).ok().unwrap();
            assert_eq!(read.select(file), selected, "{entries:?} {file}");
        }
        for bad in [&[][..], &[""], &["src/", "!"]] {
            assert!(paths(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_landing_names_its_card_and_head_in_its_body_and_a_revert_its_commit() {
        let (head, other) = ("a".repeat(40), "b".repeat(40));
        for (named, card) in [
            ("one~ship~1", "one"),
            ("One-2~ship~12", "One-2"),
            ("one~ship~x", "one~ship~x"),
            ("one", "one"),
        ] {
            let ship = format!(
                "Title\n\nCard: {named}\nPull request: example-org/app#7\nReviewed head: {head}"
            );
            assert_eq!(landed(&ship), Some(card));
        }
        for ordinary in [
            format!("Card: one\n\nReviewed head: {head}"),
            "Title\n\nCard: one".to_owned(),
            format!("Title\n\nReviewed head: {head}"),
            "Title\n\nCard: one\nReviewed head: abc".to_owned(),
            format!("Title\n\nCard: one\nReviewed head: {head}0"),
        ] {
            assert_eq!(landed(&ordinary), None, "{ordinary}");
        }
        let revert = format!("Revert {head}\n\nThis reverts commit {head}: run 9 ended failure.");
        assert_eq!(reverts(&revert).collect::<Vec<_>>(), [&head]);
        let merge = format!(
            "Revert \"x\"\n\nThis reverts commit {head}, reversing\nchanges made to {other}."
        );
        assert_eq!(reverts(&merge).collect::<Vec<_>>(), [&head]);
        assert_eq!(reverts(&format!("This reverts commit {head}.")).count(), 0);
    }
}
