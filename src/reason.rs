//! Why a write changes a card: one nonblank line the API keeps in the card's history.

use std::fmt;

use crate::api::types::RemedyWord;
use crate::error::Error;

/// One nonblank line, as the API takes a reason.
#[derive(Debug)]
pub struct Reason(String);

/// The option a command takes its reason from.
#[derive(Clone, Copy, Debug)]
pub enum Flag {
    Reason,
    /// `cm answer`, whose summary is the reason too.
    Summary,
}

#[derive(Debug)]
pub enum Problem {
    Missing(Flag),
    /// More than one line.
    Lines(Flag),
}

impl Reason {
    /// The reason a person gave with `flag`, checked before anything is sent.
    pub fn given(flag: Flag, text: Option<String>) -> Result<Self, Error> {
        match text {
            Some(text) if text.contains(['\r', '\n']) && !text.trim().is_empty() => {
                Err(Error::Reason(Problem::Lines(flag)))
            }
            Some(text) if !text.trim().is_empty() => Ok(Self(text)),
            Some(_) | None => Err(Error::Reason(Problem::Missing(flag))),
        }
    }

    /// The reason a worker reported, its lines joined so a line break loses no result. `None`
    /// when there are no words.
    pub fn reported(text: &str) -> Option<Self> {
        let line = one_line(text);
        (!line.is_empty()).then_some(Self(line))
    }

    pub fn into_text(self) -> String {
        self.0
    }
}

/// `text` with its lines joined by spaces and its blank lines dropped.
pub fn one_line(text: &str) -> String {
    text.split(['\r', '\n'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a card's bug card decided, and why.
pub struct Decision {
    pub word: RemedyWord,
    pub reason: Reason,
}

impl fmt::Display for Flag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Reason => "--reason",
            Self::Summary => "--summary",
        })
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (flag, how) = match self {
            Self::Missing(flag) => (flag, ""),
            Self::Lines(flag) => (flag, " on one line"),
        };
        write!(
            f,
            "Add {flag} \"…\"{how}: it is what the next reader of the card's history gets, \
             such as \"acceptance 2 named a file that moved\"."
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{Flag, Reason};

    #[test]
    fn a_given_reason_is_one_nonblank_line() {
        for (text, wanted) in [
            (None, "Add --reason \"…\": it is"),
            (Some(""), "Add --reason \"…\": it is"),
            (Some(" \n "), "Add --reason \"…\": it is"),
            (Some("two\nlines"), "Add --reason \"…\" on one line: it is"),
            (Some("two\rlines"), "Add --reason \"…\" on one line: it is"),
        ] {
            let refused = Reason::given(Flag::Reason, text.map(str::to_owned)).unwrap_err();
            assert!(refused.to_string().starts_with(wanted), "{refused}");
        }
        let kept = Reason::given(Flag::Summary, Some("the file moved".to_owned())).unwrap();
        assert_eq!(kept.into_text(), "the file moved");
    }

    #[test]
    fn a_reported_reason_has_its_lines_joined() {
        let joined = Reason::reported("the file moved,\r\n\n  so its line is new\n").unwrap();
        assert_eq!(joined.into_text(), "the file moved, so its line is new");
        assert!(Reason::reported(" \r\n ").is_none());
    }
}
