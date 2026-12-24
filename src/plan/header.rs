//! The TOML header a card or idea file opens with, between two `+++` lines.

use std::fmt;

use serde::Deserialize;

use crate::id::same;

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
    use super::{Header, Unheaded};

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
}
