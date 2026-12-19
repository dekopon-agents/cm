//! A deletion in C has two addresses. Blame at C's parent gives its path
//! and line in M, even after an intervening rename or insertion. Select
//! each diff's hunks in its own coordinates.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use crate::api::types::ClobberCandidate;
use crate::error::Error;
use crate::git::{self, Oid};

type Lines = BTreeMap<String, BTreeSet<usize>>;

pub(super) fn render(root: &Path, c: &ClobberCandidate) -> Result<String, Error> {
    let landed = Oid::parse(&c.merge_commit).map_err(Error::Input)?;
    let later = Oid::parse(&c.clobbering_commit).map_err(Error::Input)?;
    let parent = git::commit(root, &format!("{later}^"))?;
    let message = git::git(root, &["show", "-s", "--format=%B", later.as_str(), "--"])?;
    let change = patch(root, &later)?;
    let (original, rewritten) = blame(root, &landed, &parent, &change)?;
    if rewritten.is_empty() && c.rewritten_lines > 0 {
        return Err(Error::Input(format!(
            "no rewritten lines in {later} blame to {landed}"
        )));
    }
    let mut text = format!("\n## Message of {later}\n\n{message}\n\n## Blamed lines\n\n");
    ranges(&mut text, &original, &landed);
    ranges(&mut text, &rewritten, &parent);
    text.push_str(&format!("\n## Landed diff ({landed})\n\n"));
    select(&mut text, &patch(root, &landed)?, Side::Added, &original);
    text.push_str(&format!("\n## Later diff ({later})\n\n"));
    select(&mut text, &change, Side::Deleted, &rewritten);
    Ok(text)
}

fn ranges(text: &mut String, files: &Lines, at: &Oid) {
    for (path, lines) in files {
        let mut lines = lines.iter().copied().peekable();
        while let Some(first) = lines.next() {
            let mut last = first;
            while lines.next_if_eq(&(last + 1)).is_some() {
                last += 1;
            }
            text.push_str(&format!("{path}:{first}"));
            if last != first {
                text.push_str(&format!("-{last}"));
            }
            text.push_str(&format!("@{at}\n"));
        }
    }
}

#[derive(Clone, Copy)]
enum Side {
    Added,
    Deleted,
}

struct Hunk {
    old: String,
    new: String,
    before: usize,
    after: usize,
    text: String,
}

impl Hunk {
    /// Skip the opposite side and Git's "No newline" markers. Context
    /// advances the line number on both sides but is never evidence.
    fn changes(&self, side: Side) -> impl Iterator<Item = (usize, &str)> {
        let (start, mark) = match side {
            Side::Added => (self.after, '+'),
            Side::Deleted => (self.before, '-'),
        };
        self.text
            .lines()
            .skip(1)
            .filter(move |line| line.starts_with([' ', mark]))
            .enumerate()
            .filter_map(move |(i, line)| Some((start + i, line.strip_prefix(mark)?)))
    }
}

fn select(text: &mut String, hunks: &[Hunk], side: Side, files: &Lines) {
    let mut previous = None;
    for hunk in hunks {
        let path = match side {
            Side::Added => &hunk.new,
            Side::Deleted => &hunk.old,
        };
        let Some(lines) = files.get(path) else {
            continue;
        };
        if hunk.changes(side).any(|(n, _)| lines.contains(&n)) {
            if previous != Some(path) {
                text.push_str(&format!("--- {}\n+++ {}\n", hunk.old, hunk.new));
                previous = Some(path);
            }
            text.push_str(&hunk.text);
        }
    }
}

fn patch(root: &Path, at: &Oid) -> Result<Vec<Hunk>, Error> {
    let patch = git::git(
        root,
        &[
            "-c",
            "core.quotePath=false",
            "show",
            "--format=",
            "--root",
            "--diff-merges=first-parent",
            "--find-renames",
            "--no-prefix",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            "--unified=3",
            at.as_str(),
            "--",
        ],
    )?;
    let mut hunks = Vec::new();
    let mut lines = patch.lines().peekable();
    let (mut old, mut new) = ("", "");
    while let Some(line) = lines.next() {
        if let Some(path) = line.strip_prefix("--- ") {
            old = path.trim_end_matches('\t');
        } else if let Some(path) = line.strip_prefix("+++ ") {
            new = path.trim_end_matches('\t');
        } else if let Some(header) = line.strip_prefix("@@ -") {
            let invalid = || Error::Input(format!("cannot read Git hunk {line:?} at {at}"));
            let (before, after) = header.split_once(" +").ok_or_else(invalid)?;
            let start = |s: &str| {
                s.split([',', ' '])
                    .next()
                    .ok_or_else(invalid)?
                    .parse::<usize>()
                    .map_err(|e| Error::Input(format!("{}: {e}", invalid())))
            };
            let mut hunk = Hunk {
                old: old.into(),
                new: new.into(),
                before: start(before)?,
                after: start(after)?,
                text: format!("{line}\n"),
            };
            while let Some(body) = lines.next_if(|l| l.starts_with([' ', '+', '-', '\\'])) {
                hunk.text.push_str(body);
                hunk.text.push('\n');
            }
            hunks.push(hunk);
        }
    }
    Ok(hunks)
}

fn normalized(line: &str) -> String {
    line.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Moves can cross file boundaries, so collect additions throughout C
/// before inspecting any deletion.
fn blame(
    root: &Path,
    landed: &Oid,
    parent: &Oid,
    change: &[Hunk],
) -> Result<(Lines, Lines), Error> {
    let added: HashSet<_> = change
        .iter()
        .flat_map(|h| h.changes(Side::Added))
        .map(|(_, s)| normalized(s))
        .collect();
    let mut deleted = Lines::new();
    for hunk in change {
        let path = &hunk.old;
        if path.ends_with(".lock") || path.ends_with(".snap") || path.ends_with("package-lock.json")
        {
            continue;
        }
        for (n, line) in hunk.changes(Side::Deleted) {
            let key = normalized(line);
            if !key.chars().all(|c| "{}[]()".contains(c)) && !added.contains(&key) {
                deleted.entry(path.clone()).or_default().insert(n);
            }
        }
    }
    let mut original = Lines::new();
    let mut rewritten = Lines::new();
    for (path, lines) in deleted {
        let report = git::git(
            root,
            &[
                "-c",
                "core.quotePath=false",
                "blame",
                "--incremental",
                "--root",
                "--first-parent",
                "-w",
                "-M",
                parent.as_str(),
                "--",
                &path,
            ],
        )?;
        // Each incremental record starts with sha, original start, final
        // start, count and ends with the original filename.
        let mut rows = report.lines();
        while let Some(header) = rows.next() {
            let filename = rows
                .find_map(|row| row.strip_prefix("filename "))
                .ok_or_else(|| Error::Input(format!("incomplete blame for {path} at {parent}")))?;
            let mut fields = header.split_ascii_whitespace();
            if fields.next() != Some(landed.as_str()) {
                continue;
            }
            let mut number = || {
                fields
                    .next()
                    .ok_or_else(|| Error::Input(format!("incomplete blame header {header:?}")))?
                    .parse::<usize>()
                    .map_err(|e| Error::Input(format!("blame header {header:?}: {e}")))
            };
            let (from, to, count) = (number()?, number()?, number()?);
            for &n in lines.range(to..to + count) {
                original
                    .entry(filename.to_owned())
                    .or_default()
                    .insert(from + (n - to));
                rewritten.entry(path.clone()).or_default().insert(n);
            }
        }
    }
    Ok((original, rewritten))
}
