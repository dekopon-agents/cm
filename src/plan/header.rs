//! The TOML header a card or idea file opens with, between two `+++` lines.

use std::fmt;

use serde::Deserialize;

use crate::api::types::PromiseWord;
use crate::id::{Id, same};

/// Why a file's header could not be read.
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

/// A card file's header, as far as cm reads it.
#[derive(Deserialize)]
pub(crate) struct Header {
    pub(crate) name: Option<String>,
    pub(crate) repo: Option<String>,
    pub(crate) lane: Option<Id>,
    pub(crate) kind: Option<PromiseWord>,
    pub(crate) follows: Option<Id>,
    pub(crate) adopt: Option<serde::de::IgnoredAny>,
    pub(crate) model: Option<serde::de::IgnoredAny>,
    pub(crate) replaces: Option<Vec<Id>>,
    #[serde(default)]
    pub(crate) relies_on: Vec<String>,
    #[serde(default)]
    pub(crate) classes: Vec<String>,
}

impl Header {
    pub(crate) fn read(text: &str) -> Result<Self, Unheaded> {
        read_header(text)
    }
}

/// The fields the API needs in a new card's header.
#[derive(Deserialize)]
struct Whole {
    name: Option<String>,
    title: Option<String>,
    classes: Option<Vec<String>>,
    repo: Option<String>,
    relies_on: Option<Vec<String>>,
}

/// Everything that keeps `text` from being the file of the card whose full name is `own`: a
/// header that can't be read, or each field it lacks and a `name` that is another card's.
pub(crate) fn unfit(text: &str, own: &str) -> Vec<String> {
    let header: Whole = match read_header(text) {
        Ok(header) => header,
        Err(why) => return vec![why.to_string()],
    };
    let lacks: Vec<&str> = [
        ("name", header.name.is_none()),
        ("title", header.title.is_none()),
        ("classes", header.classes.is_none()),
        ("repo", header.repo.is_none()),
        ("relies_on", header.relies_on.is_none()),
    ]
    .into_iter()
    .filter_map(|(field, lacks)| lacks.then_some(field))
    .collect();
    let mut whys = Vec::new();
    if !lacks.is_empty() {
        whys.push(format!("its header lacks {}", lacks.join(", ")));
    }
    whys.extend(header.name.and_then(|name| misnamed(&name, own)));
    whys
}

/// Why a header's `name` is not the card whose full name is `own`, if it isn't.
pub(super) fn misnamed(name: &str, own: &str) -> Option<String> {
    (!same(name, own)).then(|| format!("its header names {name}, and this card is {own}"))
}

/// The words a card's Importance may be, strictest first.
const LEVELS: [&str; 4] = ["must hold", "should work", "cheap guard", "curiosity"];

/// Why the first line after the header that starts with `Importance:` gives none of the
/// levels, if it doesn't. A file with no such line has nothing wrong.
pub(crate) fn misjudged(text: &str) -> Option<String> {
    let given = importance(text).err()?;
    // The word alone: what a writer adds after it can run to a paragraph.
    let word = given.split(['.', ',', ';', '(', '`', '*']).next()?.trim();
    let levels = LEVELS.map(|level| format!("`{level}`")).join(", ");
    Some(format!(
        "its Importance is \"{word}\", and the levels are {levels} (no Importance line means \
         `should work`, and only the owner gives `must hold`)"
    ))
}

/// The canonical level, or the unrecognized text after the label.
pub(crate) fn importance(text: &str) -> Result<&'static str, &str> {
    const BOLD: [char; 2] = ['*', '_'];
    // A header that can't be read is refused for that; here the whole text is the body.
    let body = header_range(text).map_or(text, |header| &text[header.end..]);
    let Some(given) = body.lines().find_map(|line| {
        let (label, given) = line.split_once(':')?;
        let label = label.trim_matches(BOLD);
        label.eq_ignore_ascii_case("importance").then_some(given)
    }) else {
        return Ok("should work");
    };
    let given =
        given.trim_start_matches(|c: char| c.is_whitespace() || c == '`' || BOLD.contains(&c));
    let is = |level: &&str| {
        let word = given.get(..level.len());
        word.is_some_and(|word| word.eq_ignore_ascii_case(level))
            && !given[level.len()..].starts_with(char::is_alphanumeric)
    };
    LEVELS.into_iter().find(is).ok_or(given)
}

/// The opening TOML header shared by cards and ideas.
pub(super) fn read_header<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, Unheaded> {
    toml::from_str(&text[header_range(text)?]).map_err(Unheaded::Toml)
}

/// Byte range of the TOML, so a move can leave the delimiters and body untouched.
pub(super) fn header_range(text: &str) -> Result<std::ops::Range<usize>, Unheaded> {
    let mut lines = text.split_inclusive('\n');
    let first = lines
        .next()
        .filter(|line| line.trim_end() == "+++")
        .ok_or(Unheaded::Missing)?;
    let mut end = first.len();
    for line in lines {
        if line.trim_end() == "+++" {
            return Ok(first.len()..end);
        }
        end += line.len();
    }
    Err(Unheaded::Unclosed)
}

#[cfg(test)]
mod tests {
    use super::{Header, Unheaded, misjudged};

    #[test]
    fn a_header_is_the_toml_between_its_plus_lines() {
        let header = Header::read(
            "+++\nname = \"n\"\ntitle = \"T\"\nrepo = \"o/r\"\nclasses = [\"change\"]\nother = 1\n+++\nbody\n+++\n",
        )
        .unwrap();
        assert_eq!(header.name.as_deref(), Some("n"));
        assert_eq!(header.repo.as_deref(), Some("o/r"));
        assert_eq!(header.classes, ["change"]);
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
    fn an_importance_is_one_of_the_four_levels_or_not_given() {
        let judged = |body: &str| misjudged(&format!("+++\nname = \"n\"\n+++\n\n{body}\n"));
        for fine in [
            "Importance: must hold",
            "Importance: should work, as a guess",
            "Importance: cheap guard. Rare.",
            "importance:CURIOSITY",
            "**Importance:** Should work.",
            "**Importance**: `cheap guard`",
            "**Importance: must hold**",
            "Importance: `should work` (a guess)",
            "Work.",
            "Its Importance: must work",
            "- Importance: must work",
            "Importance matters: must work",
            // Only the first line counts.
            "Importance: should work\nImportance: must work",
        ] {
            assert_eq!(judged(fine), None, "{fine}");
        }
        for (wrong, word) in [
            ("Importance: must work (a guess).", "must work"),
            ("**IMPORTANCE:** `nice to have`, and small", "nice to have"),
            ("Work.\r\nImportance: high\r\n", "high"),
            ("Importance: should workable", "should workable"),
            ("Importance: should", "should"),
            ("Importance: élevée", "élevée"),
            ("Importance:", ""),
            (
                "Importance: must work\nImportance: should work",
                "must work",
            ),
        ] {
            let why = judged(wrong).expect(wrong);
            let said = format!("its Importance is \"{word}\", and the levels are ");
            assert!(why.starts_with(&said), "{why}");
        }
        // The header's own lines are not the body's.
        let header = "+++\nname = \"\"\"\nImportance: x\"\"\"\n+++\nImportance: curiosity\n";
        assert_eq!(misjudged(header), None);
    }
}
