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
    let own = Own::of(root, &landed, ignored)?;
    let taken = taken(root, &later, &parent, None, ignored)?;
    let (mut original, mut rewritten) = (Lines::new(), Lines::new());
    for taken in taken.get(landed.as_str()).into_iter().flatten() {
        let line = &taken.line;
        if own.holds(line) && !taken.moved {
            let from = original.entry(line.from.clone()).or_default();
            from.insert(line.source);
            let at = rewritten.entry(line.path.clone()).or_default();
            at.insert(line.number);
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
pub(super) struct Tally {
    pub(super) rewritten: u64,
    /// Lines the later commit adds back somewhere, whitespace aside.
    pub(super) moved: u64,
}

/// A line a later commit took away, and whether it adds it back somewhere.
pub(super) struct Taken {
    line: Blamed,
    moved: bool,
}

/// The lines `later` took from `parent`, by the commit that blame gives each to.
/// Blame need not look behind `floor`, the parent of the oldest landed commit.
pub(super) fn taken(
    root: &Path,
    later: &Oid,
    parent: &Oid,
    floor: Option<&Oid>,
    ignored: &Ignored,
) -> Result<BTreeMap<String, Vec<Taken>>, Error> {
    let gone = counted(&patch(root, later)?, Side::Deleted, ignored);
    let mut all = gone.changed;
    for (path, lines) in &gone.moved {
        all.entry(path.clone()).or_default().extend(lines);
    }
    let mut taken = BTreeMap::<String, Vec<Taken>>::new();
    for line in blame(root, parent, floor, &all)? {
        let moved = gone.moved.get(&line.path);
        let moved = moved.is_some_and(|lines| lines.contains(&line.number));
        let of = taken.entry(line.commit.clone()).or_default();
        of.push(Taken { line, moved });
    }
    Ok(taken)
}

/// The lines that are a landed commit's own work, by their place in it. Both a
/// pair's share and its rewritten lines are counted in these.
pub(super) struct Own(Lines);

impl Own {
    /// What `landed` added, by the filters that count the lines rewritten: a line
    /// it moved from another file, or only reformatted, was there before it.
    /// Blame finds the copies within one file.
    pub(super) fn of(root: &Path, landed: &Oid, ignored: &Ignored) -> Result<Self, Error> {
        let args = ["rev-list", "--first-parent", "--skip=1", "--max-count=1"];
        let before = git::git(root, &[&args[..], &[landed.as_str(), "--"]].concat())?;
        // A root commit has no parent.
        let before = match before.trim() {
            "" => None,
            id => Some(Oid::parse(id).map_err(Error::Input)?),
        };
        let lines = counted(&patch(root, landed)?, Side::Added, ignored).changed;
        let mut own = Lines::new();
        for line in blame(root, landed, before.as_ref(), &lines)? {
            if line.commit == landed.as_str() {
                own.entry(line.path).or_default().insert(line.number);
            }
        }
        Ok(Self(own))
    }

    pub(super) fn count(&self) -> u64 {
        self.0.values().map(|lines| lines.len() as u64).sum()
    }

    fn holds(&self, line: &Blamed) -> bool {
        let lines = self.0.get(&line.from);
        lines.is_some_and(|lines| lines.contains(&line.source))
    }

    /// Counts the lines blame gave to this commit.
    pub(super) fn tally(&self, taken: &[Taken]) -> Tally {
        let own = taken.iter().filter(|taken| self.holds(&taken.line));
        let (moved, rewritten): (Vec<_>, Vec<_>) = own.partition(|taken| taken.moved);
        Tally {
            rewritten: rewritten.len() as u64,
            moved: moved.len() as u64,
        }
    }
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
    fn path(&self, side: Side) -> &String {
        match side {
            Side::Added => &self.new,
            Side::Deleted => &self.old,
        }
    }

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
        let path = hunk.path(side);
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

/// One side's lines of a commit's diff that count, less the trivial and the ignored.
#[derive(Default)]
struct Counted {
    changed: Lines,
    /// Those the other side holds too, whitespace aside.
    moved: Lines,
}

/// Moves can cross file boundaries, so collect the other side throughout the
/// commit before inspecting any line.
fn counted(change: &[Hunk], side: Side, ignored: &Ignored) -> Counted {
    let other = match side {
        Side::Added => Side::Deleted,
        Side::Deleted => Side::Added,
    };
    let kept: HashSet<_> = change
        .iter()
        .flat_map(|h| h.changes(other))
        .map(|(_, s)| normalized(s))
        .collect();
    let mut counted = Counted::default();
    for hunk in change {
        let path = hunk.path(side);
        if ignored.path(path) {
            continue;
        }
        for (n, line) in hunk.changes(side) {
            let key = normalized(line);
            if trivial(&key) {
                continue;
            }
            let lines = match kept.contains(&key) {
                true => &mut counted.moved,
                false => &mut counted.changed,
            };
            lines.entry(path.clone()).or_default().insert(n);
        }
    }
    counted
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
