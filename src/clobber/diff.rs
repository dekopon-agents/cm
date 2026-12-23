//! A deletion in C has two addresses. Blame at C's parent gives its path
//! and line in M, even after an intervening rename or insertion. Select
//! each diff's hunks in its own coordinates. The packet and the scan count
//! with the same blame and the same filters.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::Path;

use crate::api::types::ClobberCandidate;
use crate::clobber::Ignored;
use crate::error::Error;
use crate::git::{self, Oid};

type Lines = BTreeMap<String, BTreeSet<usize>>;

pub(super) fn render(
    root: &Path,
    c: &ClobberCandidate,
    ignored: &Ignored,
) -> Result<String, Error> {
    let landed = Oid::parse(&c.merge_commit).map_err(Error::Input)?;
    let later = Oid::parse(&c.clobbering_commit).map_err(Error::Input)?;
    let parent = git::commit(root, &format!("{later}^"))?;
    let message = git::git(root, &["show", "-s", "--format=%B", later.as_str(), "--"])?;
    let change = patch(root, &later)?;
    let (mut original, mut rewritten) = (Lines::new(), Lines::new());
    for line in blame(root, &parent, None, &deleted(&change, ignored).rewritten)? {
        if line.commit == landed.as_str() {
            original.entry(line.from).or_default().insert(line.source);
            rewritten.entry(line.path).or_default().insert(line.number);
        }
    }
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

/// What one later commit did to the lines of a landed one.
#[derive(Default, Clone, Copy)]
pub(super) struct Tally {
    pub(super) rewritten: u64,
    /// Lines the later commit adds back somewhere, whitespace aside.
    pub(super) moved: u64,
}

/// The lines `later` took from `parent`, by the commit that blame gives each to.
/// Blame need not look behind `floor`, the parent of the oldest landed commit.
pub(super) fn tally(
    root: &Path,
    later: &Oid,
    parent: &Oid,
    floor: Option<&Oid>,
    ignored: &Ignored,
) -> Result<BTreeMap<String, Tally>, Error> {
    let gone = deleted(&patch(root, later)?, ignored);
    if gone.rewritten.is_empty() && gone.moved.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut all = gone.rewritten;
    for (path, lines) in &gone.moved {
        all.entry(path.clone()).or_default().extend(lines);
    }
    let mut tallies = BTreeMap::<String, Tally>::new();
    for line in blame(root, parent, floor, &all)? {
        let tally = tallies.entry(line.commit).or_default();
        let moved = gone.moved.get(&line.path);
        if moved.is_some_and(|lines| lines.contains(&line.number)) {
            tally.moved += 1;
        } else {
            tally.rewritten += 1;
        }
    }
    Ok(tallies)
}

/// How many lines a landed commit added, by the filters that count the ones
/// rewritten. Blame at the commit itself leaves out what it only reformatted.
/// Its `parent` is `None` for a root commit.
pub(super) fn added(
    root: &Path,
    landed: &Oid,
    parent: Option<&Oid>,
    ignored: &Ignored,
) -> Result<u64, Error> {
    let mut lines = Lines::new();
    for hunk in &patch(root, landed)? {
        if ignored.path(&hunk.new) {
            continue;
        }
        for (n, line) in hunk.changes(Side::Added) {
            if !trivial(&normalized(line)) {
                lines.entry(hunk.new.clone()).or_default().insert(n);
            }
        }
    }
    let own = blame(root, landed, parent, &lines)?;
    let own = own.iter().filter(|line| line.commit == landed.as_str());
    Ok(own.count() as u64)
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
    // Lines in another encoding still count, and blame has no submodule to read.
    let patch = git::bytes(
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
            "--ignore-submodules=all",
            "--unified=3",
            at.as_str(),
            "--",
        ],
    )?;
    let patch = String::from_utf8_lossy(&patch);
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

/// Blank and bracket-only lines say nothing about whose work they were.
fn trivial(key: &str) -> bool {
    key.chars().all(|c| "{}[]()".contains(c))
}

/// The lines a commit took away that count, less the trivial and the ignored.
#[derive(Default)]
struct Deleted {
    rewritten: Lines,
    moved: Lines,
}

/// Moves can cross file boundaries, so collect additions throughout C
/// before inspecting any deletion.
fn deleted(change: &[Hunk], ignored: &Ignored) -> Deleted {
    let added: HashSet<_> = change
        .iter()
        .flat_map(|h| h.changes(Side::Added))
        .map(|(_, s)| normalized(s))
        .collect();
    let mut deleted = Deleted::default();
    for hunk in change {
        if ignored.path(&hunk.old) {
            continue;
        }
        for (n, line) in hunk.changes(Side::Deleted) {
            let key = normalized(line);
            if trivial(&key) {
                continue;
            }
            let lines = match added.contains(&key) {
                true => &mut deleted.moved,
                false => &mut deleted.rewritten,
            };
            lines.entry(hunk.old.clone()).or_default().insert(n);
        }
    }
    deleted
}

/// A line of a file, and the commit, path and line it came from.
struct Blamed {
    commit: String,
    from: String,
    source: usize,
    path: String,
    number: usize,
}

/// Where each of `files`' lines at `at` came from. Lines older than `floor`
/// are given to it.
fn blame(root: &Path, at: &Oid, floor: Option<&Oid>, files: &Lines) -> Result<Vec<Blamed>, Error> {
    let floor = floor.map(|floor| format!("^{floor}"));
    let mut found = Vec::new();
    for (path, lines) in files {
        let mut args = vec![
            "-c",
            "core.quotePath=false",
            "blame",
            "--incremental",
            "--root",
            "--first-parent",
            "-w",
            "-M",
            at.as_str(),
        ];
        args.extend(floor.as_deref());
        args.extend(["--", path]);
        let report = git::bytes(root, &args)?;
        let report = String::from_utf8_lossy(&report);
        // Each incremental record starts with sha, original start, final
        // start, count and ends with the original filename.
        let mut rows = report.lines();
        while let Some(header) = rows.next() {
            let filename = rows
                .find_map(|row| row.strip_prefix("filename "))
                .ok_or_else(|| Error::Input(format!("incomplete blame for {path} at {at}")))?;
            let mut fields = header.split_ascii_whitespace();
            let commit = fields.next().unwrap_or_default();
            let mut number = || {
                fields
                    .next()
                    .ok_or_else(|| Error::Input(format!("incomplete blame header {header:?}")))?
                    .parse::<usize>()
                    .map_err(|e| Error::Input(format!("blame header {header:?}: {e}")))
            };
            let (from, to, count) = (number()?, number()?, number()?);
            found.extend(lines.range(to..to + count).map(|&n| Blamed {
                commit: commit.to_owned(),
                from: filename.to_owned(),
                source: from + (n - to),
                path: path.clone(),
                number: n,
            }));
        }
    }
    Ok(found)
}
