//! The Git checks every registration makes: a file's bytes come from `git show
//! <commit>:<path>`, and only a commit the remote's main holds, fetched by its full name
//! and compared by id, is read.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

use crate::api::types::FileBody;
use crate::error::Error;

fn run(dir: &Path, program: &str, args: &[&str]) -> Result<Output, Error> {
    Command::new(program)
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|e| Error::Tool {
            command: format!("{program} {}", args.join(" ")),
            why: e.to_string(),
        })
}

/// `git -C <dir> <args>`, its standard output when it exits 0.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    let out = run(dir, "git", args)?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_owned()),
        false => Err(Error::Tool {
            command: format!("git -C {} {}", dir.display(), args.join(" ")),
            why: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        }),
    }
}

/// Whether `git -C <dir> <args>` exits 0; 1 is no; anything else is an error.
pub fn holds(dir: &Path, args: &[&str]) -> Result<bool, Error> {
    let out = run(dir, "git", args)?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(Error::Tool {
            command: format!("git -C {} {}", dir.display(), args.join(" ")),
            why: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        }),
    }
}

/// A full commit id, 40 hex characters, that `at` names in `dir`.
pub fn commit(dir: &Path, at: &str) -> Result<String, Error> {
    git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{at}^{{commit}}"),
        ],
    )
    .map_err(|_| Error::Input(format!("{at} names no commit in {}", dir.display())))
}

/// A branch of `origin`, fetched now by its full name into its remote-tracking ref, and
/// that ref's commit id. The fetch names both ends, so neither the clone's own refspec nor
/// a local branch or tag of a like name changes what is read.
pub fn remote_tip(dir: &Path, branch: &str) -> Result<String, Error> {
    let tracking = format!("refs/remotes/origin/{branch}");
    git(
        dir,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "origin",
            &format!("+refs/heads/{branch}:{tracking}"),
        ],
    )?;
    git(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{tracking}^{{commit}}"),
        ],
    )
}

/// The remote main's tip, by object id, fetched now. The only way cm learns it.
pub fn main_tip(dir: &Path) -> Result<String, Error> {
    remote_tip(dir, "main")
}

/// Whether `origin` has the branch: `ls-remote` read for that full name exactly.
pub fn remote_has(dir: &Path, branch: &str) -> Result<bool, Error> {
    let full = format!("refs/heads/{branch}");
    let listed = git(dir, &["ls-remote", "origin", &full])?;
    Ok(listed
        .lines()
        .any(|line| line.split_once('\t').is_some_and(|(_, name)| name == full)))
}

/// The commit `at` names, once the remote's main holds it: fetched first, then resolved,
/// then judged by two ids. The only way cm says "published".
pub fn published(dir: &Path, at: &str) -> Result<String, Error> {
    let tip = main_tip(dir)?;
    let commit = commit(dir, at)?;
    match holds(dir, &["merge-base", "--is-ancestor", &commit, &tip])? {
        true => Ok(commit),
        false => Err(Error::Input(format!(
            "{commit} is not on origin/main: push it first, and register only what main holds"
        ))),
    }
}

/// The checkout a file is in, and the file's path from its root.
pub fn locate(file: &Path) -> Result<(PathBuf, String), Error> {
    let name = file
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or(Error::Input(format!("{} names no file", file.display())))?;
    let parent = match file.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        Some(_) | None => PathBuf::from("."),
    };
    let root = PathBuf::from(git(&parent, &["rev-parse", "--show-toplevel"])?);
    let prefix = git(&parent, &["rev-parse", "--show-prefix"])?;
    Ok((root, format!("{prefix}{name}")))
}

/// The SHA-256 of `bytes`, in lowercase hex.
pub fn sha256(bytes: &[u8]) -> String {
    crate::hex(&Sha256::digest(bytes))
}

/// The revision of `path` that `commit` holds in the checkout at `root`, as the API
/// registers it. The caller has checked the commit is on `origin/main`.
pub fn revision(root: &Path, path: &str, commit: &str) -> Result<FileBody, Error> {
    let out = run(root, "git", &["show", &format!("{commit}:{path}")])?;
    if !out.status.success() {
        return Err(Error::Input(format!("{commit} holds no file {path}")));
    }
    let text = String::from_utf8(out.stdout)
        .map_err(|_| Error::Input(format!("{path} at {commit} is not UTF-8")))?;
    Ok(FileBody {
        commit: commit.to_owned(),
        hash: sha256(text.as_bytes()),
        path: path.to_owned(),
        text,
    })
}

/// A file named on the command line, read at `at` once `origin/main` holds that commit.
pub fn registered(file: &Path, at: &str) -> Result<FileBody, Error> {
    let (root, path) = locate(file)?;
    let commit = published(&root, at)?;
    revision(&root, &path, &commit)
}

#[cfg(test)]
pub mod tests {
    use std::path::Path;
    use std::process::Command;

    use super::{git, registered};

    /// A repository with a bare `origin`, one file committed and pushed, and one commit
    /// that is not pushed. Returns the checkout and the two commits.
    pub fn repository(dir: &Path) -> (std::path::PathBuf, String, String) {
        let origin = dir.join("origin.git");
        let work = dir.join("work");
        let sh = |cwd: &Path, args: &[&str]| {
            let ok = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success(), "git {args:?}");
        };
        std::fs::create_dir_all(&work).unwrap();
        sh(dir, &["init", "-q", "--bare", "-b", "main", "origin.git"]);
        sh(&work, &["init", "-q", "-b", "main"]);
        sh(&work, &["config", "user.email", "t@example.invalid"]);
        sh(&work, &["config", "user.name", "t"]);
        sh(
            &work,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        std::fs::create_dir_all(work.join("cards")).unwrap();
        std::fs::write(work.join("cards/card-1.md"), "one\n").unwrap();
        sh(&work, &["add", "."]);
        sh(&work, &["commit", "-q", "-m", "one"]);
        sh(&work, &["push", "-q", "origin", "main"]);
        let pushed = git(&work, &["rev-parse", "HEAD"]).unwrap();
        std::fs::write(work.join("cards/card-1.md"), "two\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "two"]);
        let local = git(&work, &["rev-parse", "HEAD"]).unwrap();
        (work, pushed, local)
    }

    #[test]
    fn a_file_is_read_at_a_commit_on_origin_main() {
        let dir = tempfile::tempdir().unwrap();
        let (work, pushed, local) = repository(dir.path());
        let body = registered(&work.join("cards/card-1.md"), &pushed).unwrap();
        assert_eq!(
            (body.path.as_str(), body.text.as_str()),
            ("cards/card-1.md", "one\n")
        );
        assert_eq!(body.commit, pushed);
        assert_eq!(body.hash, super::sha256(b"one\n"));
        let refused = registered(&work.join("cards/card-1.md"), &local).unwrap_err();
        assert!(
            refused.to_string().contains("not on origin/main"),
            "{refused}"
        );
        assert!(registered(&work.join("cards/card-1.md"), "no-such-ref").is_err());
    }
}
