//! A name the API puts in a path, or `cm` puts in a file name: an epoch, a lane, a card,
//! a launch. Only parsing makes one, so no `/`, `..` or empty name reaches either.

use std::fmt;
use std::str::FromStr;

/// Compared without regard to ASCII case, as the API compares its ids.
#[derive(Debug, Clone, Eq, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Id(String);

impl PartialEq for Id {
    fn eq(&self, other: &Self) -> bool {
        same(&self.0, &other.0)
    }
}

/// Whether two spellings name one id, as the API compares them: for an id the API sends as
/// text, which it keeps in the spelling it was given.
pub fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl TryFrom<String> for Id {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        text.parse()
    }
}

impl From<Id> for String {
    fn from(id: Id) -> Self {
        id.0
    }
}

impl Id {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A fresh id of 128 random bits, as 32 lowercase hex digits.
    pub fn random() -> Result<Self, getrandom::Error> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes)?;
        Ok(Self(crate::hex(&bytes)))
    }
}

impl FromStr for Id {
    type Err = String;

    /// The first character a letter, a digit or `_`; the rest those, `.`, `~` or `-`.
    fn from_str(text: &str) -> Result<Self, String> {
        let mut bytes = text.bytes();
        let head = bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_');
        let tail =
            bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'~' | b'-'));
        match head && tail {
            true => Ok(Self(text.to_owned())),
            false => Err(format!(
                "{text:?} is not an id: a letter, digit or `_`, then those, `.`, `~` or `-`"
            )),
        }
    }
}

impl fmt::Display for Id {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::Id;

    #[test]
    fn an_id_admits_no_path() {
        for bad in ["", "..", ".hidden", "a/b", "a b", "-x", "lane:a"] {
            assert!(bad.parse::<Id>().is_err(), "{bad:?}");
        }
        for good in ["card-1", "demo", "a~bug~1", "_x", "v0.1"] {
            assert!(good.parse::<Id>().is_ok(), "{good:?}");
        }
    }
}
