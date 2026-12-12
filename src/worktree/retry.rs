//! Transfer a loop attempt's work into its successor's fresh clone.

use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{ClaimFile, dirty, idle};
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
    let generation = file.generation.saturating_sub(1);
    if generation == 0 {
        return Ok(());
    }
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
            if earlier.generation == generation
                && earlier.epoch == file.epoch
                && same(&earlier.card, &file.card)
                && earlier.card_kind == CardKind::Work
                && !earlier.direct
                && entry.file_name() == earlier.launch.as_str()
                && earlier.target.is_some_and(|t| {
                    t.branch == target.branch && same(&t.repository, &target.repository)
                })
            {
                return transfer(dir, &old, &target.branch);
            }
        }
    }
    Ok(())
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
    // Fetch just the card branch. Git's transport imports objects without sharing
    // the old repository's configuration, object store, or working directory.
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
    if git::git(old, &["branch", "--show-current"])? != branch {
        // check_out only uses the pending edits when HEAD is on the card branch.
        return Ok(Snapshot::Commits(tip));
    }
    idle(old, Some(branch))?;
    if !dirty(old)? {
        return Ok(Snapshot::Commits(tip));
    }

    let patch = working_patch(dir, old, scratch, &tip)?;
    // A concurrent checkout or commit can invalidate the base of the patch.
    if git::git(old, &["branch", "--show-current"])? != branch
        || git::git(old, &["rev-parse", "--verify", &reference])? != tip.as_str()
    {
        return Err(Error::Input(format!(
            "{} changed branches or commits while its work was being kept",
            old.display()
        )));
    }
    Ok(Snapshot::Edits { tip, patch })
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
    fs::copy(&source_index, &index).map_err(|e| Error::io(&source_index, e))?;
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
