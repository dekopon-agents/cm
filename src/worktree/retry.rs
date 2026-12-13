//! Transfer a loop attempt's work into its successor's fresh clone.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use super::{ClaimFile, check_index, no_operation};
use crate::api::types::{CardKind, Target};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::same;
use crate::spawn::{Class, Mode, Spec};

pub(super) fn keep(
    dir: &Path,
    file: &ClaimFile,
    target: &Target,
    roots: &[PathBuf],
) -> Result<(), Error> {
    if file.generation <= 1 || roots.is_empty() {
        return Ok(());
    }
    // The harness runs only after layout writes the claim file. A failed or
    // killed setup can consume a generation without becoming a source of work.
    let mut sources: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for root in roots {
        let entries = match fs::read_dir(root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::io(root, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| Error::io(root, e))?;
            let old = entry.path();
            if !entry.file_type().map_err(|e| Error::io(&old, e))?.is_dir()
                || entry.file_name() == file.launch.as_str()
            {
                continue;
            }
            let earlier = match ClaimFile::read(&old) {
                Ok(earlier) => earlier,
                Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    eprintln!("cm: cannot read a previous claim: {error}");
                    continue;
                }
            };
            if (1..file.generation).contains(&earlier.generation)
                && earlier.epoch == file.epoch
                && same(&earlier.card, &file.card)
                && earlier.card_kind == CardKind::Work
                && !earlier.direct
                && entry.file_name() == earlier.launch.as_str()
                && earlier.target.is_some_and(|t| {
                    t.branch == target.branch && same(&t.repository, &target.repository)
                })
            {
                sources
                    .entry(earlier.generation)
                    .or_default()
                    .entry(earlier.launch.as_str().to_ascii_lowercase())
                    .or_insert(old);
            }
        }
    }
    // A restore can reuse a generation. Without a predecessor launch in the
    // claim reply, a newer clone can still belong to the pre-restore history.
    let conflicts: Vec<_> = sources
        .iter()
        .filter(|(_, launches)| launches.len() > 1)
        .map(|(generation, launches)| {
            let ids = launches.keys().cloned().collect::<Vec<_>>().join(", ");
            format!("generation {generation} has launches {ids}")
        })
        .collect();
    if !conflicts.is_empty() {
        return Err(Error::Input(format!(
            "previous attempt is ambiguous: {}",
            conflicts.join("; ")
        )));
    }
    match sources
        .into_values()
        .next_back()
        .and_then(|launches| launches.into_values().next())
    {
        Some(old) => transfer(dir, &old, &target.branch),
        None => Ok(()),
    }
}

enum Snapshot {
    Missing,
    Commits(Oid),
    Tree { tip: Oid, tree: Oid },
}

fn transfer(dir: &Path, old: &Path, branch: &str) -> Result<(), Error> {
    let scratch = dir
        .join(".git")
        .join(format!("cm-retry-{}", std::process::id()));
    fs::create_dir(&scratch).map_err(|e| Error::io(&scratch, e))?;
    let result = (|| {
        // The old directory can disappear after lookup. Until its snapshot is
        // ready the new clone's checkout is still at origin's default branch.
        let snapshot = match capture(dir, old, branch, &scratch) {
            Ok(snapshot) => snapshot,
            Err(error) => match old.join(".git").try_exists() {
                Ok(false) => {
                    eprintln!("cm: previous attempt disappeared: {error}");
                    Snapshot::Missing
                }
                Ok(true) => return Err(error),
                Err(probe) => {
                    eprintln!("cm: {}", Error::io(old, probe));
                    return Err(error);
                }
            },
        };
        match snapshot {
            Snapshot::Missing => Ok(()),
            Snapshot::Commits(tip) => checkout(dir, branch, &tip),
            Snapshot::Tree { tip, tree } => {
                checkout(dir, branch, &tip)?;
                git::git(dir, &["read-tree", "-m", "-u", "HEAD", tree.as_str()]).map(drop)
            }
        }
    })();
    if let Err(error) = fs::remove_dir_all(&scratch) {
        eprintln!("cm: {}", Error::io(&scratch, error));
    }
    result
}

fn capture(dir: &Path, old: &Path, branch: &str, scratch: &Path) -> Result<Snapshot, Error> {
    let git_dir = old.join(".git");
    match fs::symlink_metadata(&git_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(Error::Input(format!(
                "{} is not an independent clone",
                old.display()
            )));
        }
        Err(error) => return Err(Error::io(&git_dir, error)),
    }
    let reference = format!("refs/heads/{branch}");
    if !git::holds(old, &["rev-parse", "--verify", "--quiet", &reference])? {
        return Ok(Snapshot::Missing);
    }
    let mut snapshot = git::command(dir)?;
    let mut fetch = snapshot.clone();
    fetch.args(["fetch", "--quiet", "--no-tags", "--no-recurse-submodules"]);
    run(
        fetch.clone().arg("--").arg(old).arg(&reference),
        "fetch",
        dir,
        None,
    )?;
    let tip = Oid::parse(&git::git(
        dir,
        &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
    )?)
    .map_err(Error::Input)?;
    if git::git(old, &["branch", "--show-current"])? != branch {
        return Ok(Snapshot::Commits(tip));
    }
    no_operation(old)?;
    check_index(old)?;

    snapshot.env("GIT_INDEX_FILE", stage(dir, old, scratch)?);
    // The copied index can already contain force-added claim files.
    run(
        snapshot
            .clone()
            .args(["reset", "--quiet", tip.as_str(), "--", ".cm"]),
        "reset",
        dir,
        None,
    )?;
    fetch_missing(dir, old, &snapshot, fetch)?;
    let tree = run(snapshot.arg("write-tree"), "write-tree", dir, None)?;
    let tree = Oid::parse(tree.trim_end()).map_err(Error::Input)?;
    Ok(Snapshot::Tree { tip, tree })
}

fn checkout(dir: &Path, branch: &str, tip: &Oid) -> Result<(), Error> {
    git::git(dir, &["checkout", "--quiet", "-B", branch, tip.as_str()]).map(drop)
}

/// Only `add` reads working files. It uses the old clone's ignore rules, but
/// writes both the index and the objects into the new clone.
fn stage(dir: &Path, old: &Path, scratch: &Path) -> Result<PathBuf, Error> {
    let index = scratch.join("index");
    let source_index = old.join(".git/index");
    let mut source = File::open(&source_index).map_err(|e| Error::io(&source_index, e))?;
    // Git uses the index mtime to decide when cached file stats are too close
    // to trust. Copy the timestamp from the same open index, which Git may replace.
    let modified = source
        .metadata()
        .and_then(|meta| meta.modified())
        .map_err(|e| Error::io(&source_index, e))?;
    let mut copy = File::create(&index).map_err(|e| Error::io(&index, e))?;
    io::copy(&mut source, &mut copy).map_err(|e| Error::io(&index, e))?;
    copy.set_modified(modified)
        .map_err(|e| Error::io(&index, e))?;
    // A literal .cm pathspec makes add reject the ignored directory even
    // when the pathspec is an exclusion. Match it as a glob instead.
    run(
        git::command(old)?
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_OBJECT_DIRECTORY", dir.join(".git/objects"))
            // text=auto consults the staged blob before normalizing CRLF.
            // Only add can borrow objects, relative to its -C directory.
            .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", ".git/objects")
            .args([
                "-c",
                "core.splitIndex=false",
                "add",
                "--all",
                "--",
                ".",
                ":(top,exclude,glob)[.]cm/**",
            ]),
        "add",
        old,
        None,
    )?;

    Ok(index)
}

/// A clean stat match lets add reuse an already staged blob. Such blobs
/// need not be reachable from the branch we fetched.
fn fetch_missing(dir: &Path, old: &Path, snapshot: &Spec, mut fetch: Spec) -> Result<(), Error> {
    let objects = run(
        snapshot.clone().args([
            "rev-list",
            "--objects",
            "--indexed-objects",
            "--no-object-names",
            "--missing=print",
        ]),
        "rev-list",
        dir,
        None,
    )?;
    let mut missing = String::new();
    for id in objects.lines().filter_map(|line| line.strip_prefix('?')) {
        missing.push_str(Oid::parse(id).map_err(Error::Input)?.as_str());
        missing.push('\n');
    }
    if !missing.is_empty() {
        run(
            fetch
                .args(["--stdin", "--no-write-fetch-head", "--"])
                .arg(old),
            "fetch",
            dir,
            Some(missing.as_bytes()),
        )?;
    }
    Ok(())
}

fn run(command: &Spec, operation: &str, dir: &Path, stdin: Option<&[u8]>) -> Result<String, Error> {
    let shown = format!("git {operation} in {}", dir.display());
    let output = command.start(
        &shown,
        Mode::Run {
            class: Class::Local,
            shorter: None,
            stdin,
        },
    )?;
    if !output.status.success() {
        return Err(Error::Tool {
            command: shown,
            why: format!("{}: {}", output.status, git::stderr(&output)),
        });
    }
    String::from_utf8(output.stdout).map_err(|error| Error::Tool {
        command: shown,
        why: error.to_string(),
    })
}
