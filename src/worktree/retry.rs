//! Transfer a loop attempt's work into its successor's fresh clone.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use super::message::{Backup, Record};
use super::{ClaimFile, INDEX_ENTRIES, MergeState, OperationCheck, check_index, check_operations};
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
                // Lanes can share a worktrees root. A merge is never a source,
                // even when counting launches to detect an ambiguous restore.
                && !same(earlier.lane.as_str(), super::MERGE)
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
    Tree {
        tip: Oid,
        tree: Oid,
        backup: Option<Backup>,
    },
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
            Snapshot::Tree { tip, tree, backup } => {
                checkout(dir, branch, &tip)?;
                git::git(dir, &["read-tree", "-m", "-u", "HEAD", tree.as_str()])?;
                if let Some(backup) = backup {
                    backup.restore(dir)?;
                }
                Ok(())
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
    if let MergeState::InProgress = check_operations(old, OperationCheck::Retry)? {
        eprintln!(
            "cm: keeping only branch commits, leaving the unfinished merge and all uncommitted changes in {old:?}"
        );
        return Ok(Snapshot::Commits(tip));
    }

    let record = Record::lock(old)?;
    let index = copy_index(&git_dir, scratch)?;
    snapshot.env("GIT_INDEX_FILE", &index);
    let entries = run_bytes(snapshot.clone().args(INDEX_ENTRIES), "ls-files", dir, None)?;
    check_index(old, &entries)?;
    fetch_missing(dir, old, &snapshot, fetch)?;
    // An untracked original ignored only by the old clone must stay there.
    // Use the same decision for staging, resetting and restoring the path.
    let mut backup = record.read()?;
    if let Some(file) = &backup {
        let path = format!("./{}", file.path.display());
        if git::holds(old, &["check-ignore", "-q", "--", &path])? {
            backup = None;
        }
    }
    stage(dir, old, &index, backup.as_ref())?;
    // Neither claim files nor an interrupted last message belong in the
    // snapshot, even if the worker had already added them to the old index.
    let mut reset = snapshot.clone();
    reset.args([
        "--literal-pathspecs",
        "reset",
        "--quiet",
        tip.as_str(),
        "--",
        ".cm",
    ]);
    if let Some(file) = &backup {
        reset.arg(&file.path);
    }
    run(&reset, "reset", dir, None)?;
    let tree = run(snapshot.arg("write-tree"), "write-tree", dir, None)?;
    let tree = Oid::parse(tree.trim_end()).map_err(Error::Input)?;
    Ok(Snapshot::Tree { tip, tree, backup })
}

fn checkout(dir: &Path, branch: &str, tip: &Oid) -> Result<(), Error> {
    git::git(dir, &["checkout", "--quiet", "-B", branch, tip.as_str()]).map(drop)
}

fn copy_index(git_dir: &Path, scratch: &Path) -> Result<PathBuf, Error> {
    // Even reading a split index refreshes its shared file. Let Git find
    // the base beside the private index, including for the ls-files check.
    for entry in fs::read_dir(git_dir).map_err(|e| Error::io(git_dir, e))? {
        let entry = entry.map_err(|e| Error::io(git_dir, e))?;
        let name = entry.file_name();
        if !name.as_encoded_bytes().starts_with(b"sharedindex.") {
            continue;
        }
        let path = entry.path();
        if entry
            .file_type()
            .map_err(|e| Error::io(&path, e))?
            .is_file()
        {
            fs::copy(&path, scratch.join(name)).map_err(|e| Error::io(&path, e))?;
        }
    }
    let index = scratch.join("index");
    let source_index = git_dir.join("index");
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
    Ok(index)
}

/// Only `add` reads working files. The old common directory supplies config
/// and ignore rules. The new Git directory keeps split-index lookups away
/// from the original, and the explicit object directory takes all writes.
fn stage(dir: &Path, old: &Path, index: &Path, backup: Option<&Backup>) -> Result<(), Error> {
    // A literal .cm pathspec makes add reject the ignored directory even
    // when the pathspec is an exclusion. Match it as a glob instead.
    let mut add = git::command(old)?;
    add.env("GIT_DIR", dir.join(".git"))
        .env("GIT_COMMON_DIR", old.join(".git"))
        .env("GIT_WORK_TREE", old)
        .env("GIT_INDEX_FILE", index)
        .env("GIT_OBJECT_DIRECTORY", dir.join(".git/objects"))
        .args([
            "-c",
            "core.splitIndex=false",
            "add",
            "--all",
            "--",
            ".",
            ":(top,exclude,glob)[.]cm/**",
        ]);
    if let Some(file) = backup {
        add.arg(format!(":(top,exclude,literal){}", file.path.display()));
    }
    run(&add, "add", old, None).map(drop)
}

/// Before `add`, bring over staged blobs the branch fetch missed. Git can
/// reuse them on a stat match or consult them for text=auto. Using the old
/// store as an alternate would let Git update timestamps on matching blobs.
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
    let bytes = run_bytes(command, operation, dir, stdin)?;
    String::from_utf8(bytes).map_err(|error| Error::Tool {
        command: format!("git {operation} in {}", dir.display()),
        why: error.to_string(),
    })
}

fn run_bytes(
    command: &Spec,
    operation: &str,
    dir: &Path,
    stdin: Option<&[u8]>,
) -> Result<Vec<u8>, Error> {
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
    Ok(output.stdout)
}
