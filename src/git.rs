//! The Git checks every registration makes: a file's bytes come from `git show
//! <commit>:<path>`, and only a commit the remote's main holds, fetched by its full name
//! and compared by id, is read.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use sha2::{Digest, Sha256};

use crate::api::types::FileBody;
use crate::error::Error;

/// The variables that point Git at another repository, index, object store or history
/// than the one `-C` names (`git rev-parse --local-env-vars`, less the configuration
/// ones), and the pathspec modes that `--literal-pathspecs` cannot be combined with.
const REDIRECTS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_SHALLOW_FILE",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

/// Every Git cm starts: it reads the repository `-C` names, with its objects as stored
/// (no replacement refs, no grafts file), and never waits on a prompt nobody can answer.
pub fn command(dir: &Path) -> Command {
    let mut command = Command::new("git");
    for name in REDIRECTS {
        command.env_remove(name);
    }
    command
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(dir);
    command
}

fn run(dir: &Path, args: &[&str]) -> Result<Output, Error> {
    command(dir).args(args).output().map_err(|e| Error::Tool {
        command: format!("git {}", args.join(" ")),
        why: e.to_string(),
    })
}

/// `git -C <dir> <args>`, its standard output when it exits 0.
pub fn git(dir: &Path, args: &[&str]) -> Result<String, Error> {
    let out = run(dir, args)?;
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
    let out = run(dir, args)?;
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
/// a local branch or tag of a like name changes what is read; a shallow clone is made
/// whole, so every published commit is in it with its history.
pub fn remote_tip(dir: &Path, branch: &str) -> Result<String, Error> {
    let tracking = format!("refs/remotes/origin/{branch}");
    let refspec = format!("+refs/heads/{branch}:{tracking}");
    let mut fetch = vec!["fetch", "--quiet", "--no-tags"];
    if git(dir, &["rev-parse", "--is-shallow-repository"])? == "true" {
        fetch.push("--unshallow");
    }
    fetch.extend(["origin", refspec.as_str()]);
    git(dir, &fetch)?;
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
/// registers it: one tree entry, a regular file, read by its id. A folder, a symlink or a
/// submodule there is refused. The caller has checked the commit is on `origin/main`.
pub fn revision(root: &Path, path: &str, commit: &str) -> Result<FileBody, Error> {
    let missing = || Error::Input(format!("{commit} holds no file {path}"));
    let listed = run(root, &["ls-tree", "-z", "--full-tree", commit, "--", path])?;
    if !listed.status.success() {
        return Err(missing());
    }
    let entries: Vec<&[u8]> = listed
        .stdout
        .split(|b| *b == 0)
        .filter(|e| !e.is_empty())
        .collect();
    let id = match entries.as_slice() {
        [entry] => match std::str::from_utf8(entry)
            .ok()
            .and_then(|e| e.split_once('\t'))
        {
            Some((meta, name)) if name == path => match meta.split(' ').collect::<Vec<_>>()[..] {
                ["100644" | "100755", "blob", id] => id.to_owned(),
                _ => return Err(missing()),
            },
            Some(_) | None => return Err(missing()),
        },
        _ => return Err(missing()),
    };
    let out = run(root, &["cat-file", "blob", &id])?;
    if !out.status.success() {
        return Err(missing());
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

/// The commit of `head`'s history that last changed `path`, by plumbing that reads no
/// `log.*` setting. The only way cm names it.
pub fn last_change(root: &Path, head: &str, path: &str) -> Result<String, Error> {
    let changed = git(
        root,
        &["--literal-pathspecs", "rev-list", "-1", head, "--", path],
    )?;
    match changed.is_empty() {
        true => Err(Error::Input(format!("{path} was never committed"))),
        false => Ok(changed),
    }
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

    use super::{git, last_change, registered, revision};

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
    fn only_a_regular_file_is_read_and_the_last_change_is_of_the_path_as_written() {
        let dir = tempfile::tempdir().unwrap();
        let (work, _, _) = repository(dir.path());
        let sh = |args: &[&str]| git(&work, args).unwrap();
        std::fs::create_dir_all(work.join("rules")).unwrap();
        std::fs::write(work.join("rules/[a].md"), "bracketed\n").unwrap();
        std::os::unix::fs::symlink("card-1.md", work.join("cards/link")).unwrap();
        std::fs::create_dir_all(work.join("cards/sub")).unwrap();
        std::fs::write(work.join("cards/sub/x.md"), "x\n").unwrap();
        sh(&["add", "--all"]);
        sh(&["commit", "-q", "-m", "bracketed"]);
        let bracketed = sh(&["rev-parse", "HEAD"]);
        std::fs::write(work.join("rules/a.md"), "plain\n").unwrap();
        sh(&["add", "--all"]);
        sh(&["commit", "-q", "-m", "plain"]);
        let head = sh(&["rev-parse", "HEAD"]);
        assert_eq!(
            last_change(&work, &head, "rules/[a].md").unwrap(),
            bracketed
        );
        for path in ["cards/sub", "cards/link", "cards", "cards/sub/"] {
            assert!(revision(&work, path, &head).is_err(), "{path}");
        }
        assert_eq!(
            revision(&work, "cards/sub/x.md", &head).unwrap().text,
            "x\n"
        );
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
