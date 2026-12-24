//! Asks crates.io whether each crate a release publishes is there yet: Trusted Publishing can't
//! create one, and a release finds that out only once its tags are pushed.

use std::fmt;
use std::io;
use std::path::Path;
use std::time::Duration;

use reqwest::{Client, StatusCode, Url};

use crate::registry::Chain;

/// How often one name is asked before crates.io counts as not answering.
const TRIES: u32 = 3;
const PAUSE: Duration = Duration::from_secs(2);

/// Why a list can't be used.
#[derive(Debug)]
pub enum Unusable {
    Unread(io::Error),
    /// Nothing to ask about, which must not read as "all exist".
    NoNames,
    NotAName {
        line: usize,
        text: String,
    },
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unread(error) => write!(f, "could not read it: {error}"),
            Self::NoNames => f.write_str("no crate names in it: list one a line"),
            Self::NotAName { line, text } => write!(
                f,
                "line {line}: {text:?} is not a crate name: one a line, of letters, digits, \
                 '-' and '_', with comments after '#'"
            ),
        }
    }
}

/// The crate names in the file, or everything wrong with it.
pub fn read(file: &Path) -> Result<Vec<String>, Vec<Unusable>> {
    let text = std::fs::read_to_string(file).map_err(|error| vec![Unusable::Unread(error)])?;
    names(&text)
}

fn names(text: &str) -> Result<Vec<String>, Vec<Unusable>> {
    let mut names = Vec::new();
    let mut unusable = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let name = line.split_once('#').map_or(line, |(name, _)| name).trim();
        if name.is_empty() {
            continue;
        }
        // The name goes into a URL as it is.
        if name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            names.push(name.to_owned());
        } else {
            unusable.push(Unusable::NotAName {
                line: index + 1,
                text: name.to_owned(),
            });
        }
    }
    if !unusable.is_empty() {
        Err(unusable)
    } else if names.is_empty() {
        Err(vec![Unusable::NoNames])
    } else {
        Ok(names)
    }
}

enum Answer {
    Exists,
    Missing,
}

/// What a try got instead of an answer. Only a 404 says a crate is missing.
#[derive(Debug)]
pub enum Fault {
    Status(StatusCode),
    Unreachable(reqwest::Error),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => write!(f, "status {}", status.as_u16()),
            Self::Unreachable(error) => write!(f, "could not reach it: {}", Chain(error)),
        }
    }
}

/// The name crates.io gave no answer for, where asking stopped.
#[derive(Debug)]
pub struct Stopped {
    pub name: String,
    pub fault: Fault,
    /// How many names after it were never asked.
    pub unasked: usize,
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            name,
            fault,
            unasked,
        } = self;
        write!(
            f,
            "{name}: no answer from crates.io after {TRIES} tries: {fault}. This doesn't say the \
             crate is missing. Names after it, not asked: {unasked}. Run this again once crates.io \
             answers"
        )
    }
}

/// What crates.io said about a list.
#[derive(Debug, Default)]
pub struct Found {
    pub missing: Vec<String>,
    pub stopped: Option<Stopped>,
}

/// Asks about each name in turn, up to the first that gets no answer: the ones after it would
/// each wait through an outage too.
pub async fn ask(client: &Client, registry: &Url, names: &[String]) -> Found {
    let mut found = Found::default();
    for (index, name) in names.iter().enumerate() {
        match answer(client, registry, name).await {
            Ok(Answer::Exists) => {}
            Ok(Answer::Missing) => found.missing.push(name.clone()),
            Err(fault) => {
                found.stopped = Some(Stopped {
                    name: name.clone(),
                    fault,
                    unasked: names.len() - index - 1,
                });
                break;
            }
        }
    }
    found
}

/// One name's answer, or the last try's fault.
async fn answer(client: &Client, registry: &Url, name: &str) -> Result<Answer, Fault> {
    let base = registry.as_str().trim_end_matches('/');
    let url = format!("{base}/api/v1/crates/{name}");
    let mut tried = 1;
    loop {
        let fault = match client.get(&url).send().await {
            Ok(response) => match response.status() {
                StatusCode::OK => return Ok(Answer::Exists),
                StatusCode::NOT_FOUND => return Ok(Answer::Missing),
                status => Fault::Status(status),
            },
            Err(error) => Fault::Unreachable(error),
        };
        if tried == TRIES {
            return Err(fault);
        }
        tried += 1;
        tokio::time::sleep(PAUSE).await;
    }
}
