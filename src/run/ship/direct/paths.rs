//! Evidence for a missing run, from the one commit ship put on main.

use std::collections::BTreeMap;
use std::path::Path;

use serde_yaml_ng::Value;

use super::MAIN;
use crate::error::Error;
use crate::git::{self, Oid};

#[derive(Clone, Copy)]
pub(super) enum Paths {
    Excluded,
    Matched,
    Unknown,
}

const WORKFLOWS: &str = ".github/workflows/";

pub(super) fn for_push(dir: &Path, landed: &Oid, parent: &Oid) -> BTreeMap<String, Paths> {
    read(dir, landed, parent).unwrap_or_else(|why| {
        eprintln!("cm run: ship: cannot check workflow paths for {landed}: {why}");
        BTreeMap::new()
    })
}

/// Never fetch missing objects or interpret local replacements as the pushed tree.
fn local_git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    git::git(
        dir,
        &[&["--no-lazy-fetch", "--no-replace-objects"], args].concat(),
    )
}

/// Recovery needs the push's grant before it knows which runs to look for.
pub(super) fn verified_parent(dir: &Path, landed: &Oid, after: &Oid) -> bool {
    match local_git(dir, &["rev-parse", &format!("{landed}^@")]) {
        Ok(parents) => parents == after.as_str(),
        Err(why) => {
            eprintln!("cm run: ship: cannot check the parent of {landed}: {why}");
            false
        }
    }
}

fn read(dir: &Path, landed: &Oid, after: &Oid) -> Result<BTreeMap<String, Paths>, Error> {
    let local = |args: &[&str]| local_git(dir, args);
    // With rename detection off a move contributes both the deleted and the added path.
    let diff = local(&[
        "diff-tree",
        "--no-commit-id",
        "-r",
        "--name-only",
        "-z",
        "--no-renames",
        "--no-relative",
        "--ignore-submodules=none",
        after.as_str(),
        landed.as_str(),
        "--",
    ])?;
    let Some(files) = diff.strip_suffix('\0') else {
        return Ok(BTreeMap::new());
    };
    let changed: Vec<_> = files.split('\0').collect();
    if changed
        .iter()
        .any(|p| p.is_empty() || p.starts_with(WORKFLOWS))
    {
        return Ok(BTreeMap::new());
    }

    let tree = local(&[
        "ls-tree",
        "-z",
        "--full-tree",
        landed.as_str(),
        "--",
        WORKFLOWS,
    ])?;
    let mut found = BTreeMap::new();
    for entry in tree.split_terminator('\0') {
        let Some((meta, file)) = entry.split_once('\t') else {
            return Ok(BTreeMap::new());
        };
        if !file.ends_with(".yml") && !file.ends_with(".yaml") {
            continue;
        }
        let Some(id) = meta
            .strip_prefix("100644 blob ")
            .or_else(|| meta.strip_prefix("100755 blob "))
        else {
            return Ok(BTreeMap::new());
        };
        let blob = local(&["cat-file", "blob", id])?;
        let workflow: Value = serde_yaml_ng::from_str(&blob)
            .map_err(|why| Error::Input(format!("cannot read {file} at {landed}: {why}")))?;
        let Some(name) = workflow["name"].as_str().filter(|n| !n.trim().is_empty()) else {
            continue;
        };
        found
            .entry(name.to_owned())
            .and_modify(|paths| *paths = Paths::Unknown)
            .or_insert_with(|| {
                classify(&workflow["on"]["push"], &changed).unwrap_or(Paths::Unknown)
            });
    }
    Ok(found)
}

/// Only a push filter that includes main and has at least one positive path.
fn classify(push: &Value, changed: &[&str]) -> Option<Paths> {
    let push = push.as_mapping()?;
    if push
        .keys()
        .any(|k| !matches!(k.as_str(), Some("branches" | "paths")))
    {
        return None;
    }
    if let Some(branches) = push.get("branches") {
        let branches = branches.as_sequence()?;
        if !branches.iter().all(|b| b.as_str().is_some_and(literal))
            || !branches.iter().any(|b| b.as_str() == Some(MAIN))
        {
            return None;
        }
    }
    let mut result = None;
    for pattern in push.get("paths")?.as_sequence()? {
        let pattern = pattern.as_str()?;
        if pattern.starts_with('!') {
            // A negative can undo a match, but cannot add one. A later
            // positive can still establish a match on its own.
            if matches!(result, Some(Paths::Matched)) {
                result = Some(Paths::Unknown);
            }
            continue;
        }
        let paths = result.get_or_insert(Paths::Excluded);
        match matches_path(pattern, changed) {
            Some(true) => *paths = Paths::Matched,
            None if matches!(paths, Paths::Excluded) => *paths = Paths::Unknown,
            _ => {}
        }
    }
    result
}

fn literal(path: &str) -> bool {
    path.split('/').all(|part| {
        !matches!(part, "" | "." | "..")
            && part
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ' '))
    })
}

/// Complete literal directories required even by a glob we cannot evaluate.
fn glob_directory(pattern: &str) -> Option<&str> {
    let (before, _) = pattern.split_once(['*', '?', '+', '['])?;
    let slash = before.rfind('/')?;
    // A '?' immediately after the slash makes the slash optional.
    if !literal(&before[..slash]) || pattern[slash..].starts_with("/?") {
        return None;
    }
    Some(&before[..=slash])
}

/// A literal file, a whole subtree, or a file below zero or more directories.
fn matches_path(pattern: &str, changed: &[&str]) -> Option<bool> {
    if let Some(dir) = glob_directory(pattern)
        && !changed.iter().any(|path| path.starts_with(dir))
    {
        return Some(false);
    }
    let Some((prefix, suffix)) = pattern.split_once("**") else {
        return literal(pattern).then(|| changed.contains(&pattern));
    };
    if !prefix.is_empty() && !literal(prefix.strip_suffix('/')?) {
        return None;
    }
    if !suffix.is_empty() && !literal(suffix.strip_prefix('/')?) {
        return None;
    }
    Some(changed.iter().any(|path| {
        path.strip_prefix(prefix).is_some_and(|rest| {
            suffix.is_empty() || suffix.strip_prefix('/') == Some(rest) || rest.ends_with(suffix)
        })
    }))
}
