//! A writer's declaration is local. Only the digest depends on the card's contents.

use std::collections::HashSet;
use std::fmt;
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Error, git};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Declaration {
    version: Value,
    card_sha256: Value,
    ambition: Value,
    source: Value,
    promises: Vec<Promise>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Promise {
    id: Value,
    statement: Value,
    verification: Value,
}

#[derive(Debug)]
pub enum Problem {
    Expected(String, &'static str),
    UnknownKey(String),
    Mismatch,
    RepeatedId(usize),
    UnknownStatement(usize),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Expected(field, what) => write!(f, "{field} must be {what}"),
            Self::UnknownKey(field) => write!(f, "unknown field {field}"),
            Self::Mismatch => f.write_str("card_sha256 does not match the draft bytes"),
            Self::RepeatedId(i) => write!(f, "promises[{i}].id repeats an earlier id"),
            Self::UnknownStatement(i) => write!(f, "promises[{i}].statement cannot be \"unknown\""),
        }
    }
}

pub fn check(file: &Path, declaration: &Path) -> Result<(), Error> {
    let card = std::fs::read(file).map_err(|e| Error::io(file, e))?;
    let bytes = std::fs::read(declaration).map_err(|e| Error::io(declaration, e))?;
    // Inspect the value for field paths and all conflicts in one pass. Decode the
    // original bytes before printing: a Value alone silently drops repeated keys.
    let invalid = |e| Error::Input(format!("{}: {e}", declaration.display()));
    let given: Value = serde_json::from_slice(&bytes).map_err(invalid)?;
    let problems = validate(&given, &git::sha256(&card));
    if !problems.is_empty() {
        return Err(Error::Promises(problems));
    }
    let checked: Declaration = serde_json::from_slice(&bytes).map_err(invalid)?;
    let json = serde_json::to_string(&checked).map_err(invalid)?;
    writeln!(std::io::stdout().lock(), "{json}").map_err(|e| Error::io(Path::new("<stdout>"), e))
}

fn validate(given: &Value, digest: &str) -> Vec<Problem> {
    let mut problems = Vec::new();
    let Some(fields) = given.as_object() else {
        return vec![Problem::Expected("declaration".into(), "a JSON object")];
    };
    for key in fields.keys() {
        if !matches!(
            key.as_str(),
            "version" | "card_sha256" | "ambition" | "source" | "promises"
        ) {
            problems.push(Problem::UnknownKey(key.clone()));
        }
    }
    if given["version"].as_u64() != Some(1) {
        problems.push(Problem::Expected("version".into(), "the integer 1"));
    }
    match given["card_sha256"].as_str() {
        Some(hash) if hash == digest => {}
        Some(hash)
            if hash.len() == 64 && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) =>
        {
            problems.push(Problem::Mismatch);
        }
        _ => problems.push(Problem::Expected(
            "card_sha256".into(),
            "64 lowercase hexadecimal digits",
        )),
    }
    for key in ["ambition", "source"] {
        nonblank(&given[key], key.into(), &mut problems);
    }
    let Some(items) = given["promises"].as_array().filter(|a| !a.is_empty()) else {
        problems.push(Problem::Expected("promises".into(), "a nonempty array"));
        return problems;
    };
    let mut ids = HashSet::new();
    for (i, item) in items.iter().enumerate() {
        let at = format!("promises[{i}]");
        let Some(fields) = item.as_object() else {
            problems.push(Problem::Expected(at, "an object"));
            continue;
        };
        for key in fields.keys() {
            if !matches!(key.as_str(), "id" | "statement" | "verification") {
                problems.push(Problem::UnknownKey(format!("{at}.{key}")));
            }
        }
        if let Some(id) = nonblank(&item["id"], format!("{at}.id"), &mut problems)
            && !ids.insert(id)
        {
            problems.push(Problem::RepeatedId(i));
        }
        if let Some(statement) =
            nonblank(&item["statement"], format!("{at}.statement"), &mut problems)
            && statement.trim() == "unknown"
        {
            problems.push(Problem::UnknownStatement(i));
        }
        nonblank(
            &item["verification"],
            format!("{at}.verification"),
            &mut problems,
        );
    }
    problems
}

fn nonblank<'a>(value: &'a Value, field: String, problems: &mut Vec<Problem>) -> Option<&'a str> {
    match value.as_str() {
        Some(s) if !s.trim().is_empty() => Some(s),
        _ => {
            problems.push(Problem::Expected(field, "a nonblank string"));
            None
        }
    }
}
