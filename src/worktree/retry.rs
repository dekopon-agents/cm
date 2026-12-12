//! Transfer a loop attempt's work into its successor's fresh clone.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{ClaimFile, changes, idle};
use crate::api::types::{CardKind, Target};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::same;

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
    Edits { tip: Oid, patch: PathBuf },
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
            Snapshot::Edits { tip, patch } => {
                checkout(dir, branch, &tip)?;
                run(
                    git::command(dir)
                        .args([
                            "apply",
                            "--index",
                            "--allow-empty",
                            "--whitespace=nowarn",
                            "--",
                        ])
                        .arg(patch),
                    "git apply in",
                    dir,
                )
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
    // Allow one recapture if the old worker changes paths, commits or checks
    // out another branch while we read. Continued movement gives the claim back.
    for _ in 0..2 {
        // Fetch just the card branch through Git's transport so the clones
        // share no configuration, object store, or working directory.
        run(
            git::command(dir)
                .args([
                    "fetch",
                    "--quiet",
                    "--no-tags",
                    "--no-recurse-submodules",
                    "--",
                ])
                .arg(old)
                .arg(&reference),
            "git fetch from",
            old,
        )?;
        let tip = Oid::parse(&git::git(
            dir,
            &["rev-parse", "--verify", "FETCH_HEAD^{commit}"],
        )?)
        .map_err(Error::Input)?;
        let current = git::git(old, &["branch", "--show-current"])?;
        // check_out only keeps pending edits when HEAD is on the card branch.
        let patch = if current == branch {
            idle(old, Some(branch))?;
            let before = changes(old)?;
            let patch = if before.is_empty() {
                None
            } else {
                Some(working_patch(dir, old, scratch, &tip)?)
            };
            // A file renamed after intent-to-add can be missing from the patch
            // under both names. Check status even if the first read was clean.
            if changes(old)? != before {
                continue;
            }
            patch
        } else {
            None
        };

        // A clean or detached source may have just committed the edit we would
        // otherwise have captured in the patch. Validate those snapshots too.
        if git::git(old, &["branch", "--show-current"])? == current
            && git::git(old, &["rev-parse", "--verify", &reference])? == tip.as_str()
        {
            return Ok(match patch {
                Some(patch) => Snapshot::Edits { tip, patch },
                None => Snapshot::Commits(tip),
            });
        }
    }
    Err(Error::Input(format!(
        "{} changed branches, commits or pending paths during both attempts to keep its work",
        old.display()
    )))
}

fn checkout(dir: &Path, branch: &str, tip: &Oid) -> Result<(), Error> {
    git::git(dir, &["checkout", "--quiet", "-B", branch, tip.as_str()]).map(drop)
}

/// Put untracked paths in a private index as intent-to-add so one binary diff
/// describes both tracked and untracked changes. Git still reads the old ignore
/// rules, but every write goes into the new clone.
fn working_patch(dir: &Path, old: &Path, scratch: &Path, tip: &Oid) -> Result<PathBuf, Error> {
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
    run(
        git::command(old)
            .env("GIT_INDEX_FILE", &index)
            .env("GIT_OBJECT_DIRECTORY", dir.join(".git/objects"))
            .args([
                "-c",
                "core.splitIndex=false",
                "add",
                "--intent-to-add",
                "--all",
            ]),
        "git add to the snapshot index for",
        old,
    )?;
    let patch = scratch.join("changes.patch");
    let output = File::create(&patch).map_err(|e| Error::io(&patch, e))?;
    run(
        git::command(old)
            .env("GIT_INDEX_FILE", &index)
            .args([
                "--no-optional-locks",
                "diff",
                "--binary",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--no-relative",
                "--no-renames",
                "--ignore-submodules=none",
                "--submodule=short",
                "--src-prefix=a/",
                "--dst-prefix=b/",
                tip.as_str(),
                "--",
            ])
            .args([".", ":(top,exclude).cm"])
            .stdout(Stdio::from(output)),
        "git diff in",
        old,
    )?;
    Ok(patch)
}

fn run(command: &mut Command, operation: &str, dir: &Path) -> Result<(), Error> {
    let failed = |why| Error::Tool {
        command: format!("{operation} {}", dir.display()),
        why,
    };
    let output = command.output().map_err(|e| failed(e.to_string()))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(failed(format!("{}: {}", output.status, stderr.trim())))
    }
}
