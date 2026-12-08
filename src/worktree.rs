//! A worker's worktree: what `cm claim --worktree` lays out before the work, and what
//! `cm submit`, `cm verdict`, `cm bug-result`, `cm ask` and `cm release` do with it
//! when they report, so a worker never computes a patch id or checks a commit by hand.
//!
//! One folder holds one lane's newest claim, in `.cm/claim.json`. A report given a
//! `--launch` that file was not written for does nothing.

use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::api::types::{ClaimReplyClaimed, Pin, RevisionBody};
use crate::error::Error;
use crate::git::{git, holds};
use crate::id::Id;

pub const CLAIM: &str = ".cm/claim.json";
pub const UNSENT: &str = ".cm/unsent.json";
const PACKET: &str = ".cm/packet.md";
const SCHEMA: &str = ".cm/result.schema.json";
const RESULT: &str = ".cm/result.json";

/// What kind of card the claim is, as far as its answer tells: a work card holds its
/// own file; a gate card names the submission it judges; a preflight or bug card is
/// one the store made, and the answer does not tell those two apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Work,
    Gate,
    Made,
}

/// Where the worktree was put for the claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "checkout", rename_all = "lowercase", deny_unknown_fields)]
pub enum Checkout {
    /// A work card in a repository that takes pull requests: its branch, from `base`.
    Branch { name: String, base: String },
    /// Everything else: `HEAD` detached at this commit.
    Detached { commit: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimFile {
    pub epoch: Id,
    pub lane: Id,
    pub card: String,
    pub claim: String,
    pub launch: Id,
    pub generation: u64,
    pub lease_until: Option<u64>,
    pub kind: Kind,
    pub checkout: Checkout,
    pub pins: Vec<Pin>,
    pub judges: Option<RevisionBody>,
    pub reap: Vec<String>,
}

impl ClaimFile {
    pub fn read(dir: &Path) -> Result<Self, Error> {
        let path = dir.join(CLAIM);
        let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        serde_json::from_str(&text).map_err(|e| Error::Input(format!("{}: {e}", path.display())))
    }

    /// The claim file in `dir`, refused when it was written for another launch.
    pub fn held(dir: &Path, launch: &Id) -> Result<Self, Error> {
        let file = Self::read(dir)?;
        match file.launch == *launch {
            true => Ok(file),
            false => Err(Error::Stale(format!(
                "{} was written for launch {}, not {launch}: a later claim holds this folder",
                dir.join(CLAIM).display(),
                file.launch
            ))),
        }
    }
}

/// Step 1's rules for a path to reap: relative, no `..`, outside `.git` and `.cm`,
/// holding no tracked file, and ignored by Git as a folder. One that does not exist
/// yet is accepted.
pub fn reapable(dir: &Path, path: &str) -> Result<(), Error> {
    let bad = |why: &str| Err(Error::Input(format!("--reap {path}: {why}")));
    let parts: Vec<Component> = Path::new(path).components().collect();
    if path.is_empty() || Path::new(path).is_absolute() {
        return bad("it must be a path inside the worktree");
    }
    if parts.iter().any(|c| !matches!(c, Component::Normal(_))) {
        return bad("it may hold no `..` or `.`");
    }
    if matches!(parts.first(), Some(Component::Normal(first)) if *first == ".git" || *first == ".cm")
    {
        return bad("it may not be inside .git or .cm");
    }
    if !git(dir, &["ls-files", "--", path])?.is_empty() {
        return bad("it holds a tracked file");
    }
    if !holds(dir, &["check-ignore", "-q", "--", &format!("{path}/")])? {
        return bad("Git does not ignore it as a folder");
    }
    Ok(())
}

/// Before anything is claimed: no report is waiting to be sent, and every reap path
/// meets the rules.
pub fn ready(dir: &Path, reap: &[String]) -> Result<(), Error> {
    let unsent = dir.join(UNSENT);
    if unsent.exists() {
        return Err(Error::Input(format!(
            "{} holds a report that never reached the API: send it with `cm work --resend --worktree {}` first",
            unsent.display(),
            dir.display()
        )));
    }
    reap.iter().try_for_each(|path| reapable(dir, path))
}

/// The commit a gate card's worktree is put on: the head of what it judges.
fn judged(judges: &RevisionBody) -> &str {
    match judges {
        RevisionBody::PullBody(pull) => &pull.head,
        RevisionBody::CommitBody(commit) => &commit.commit,
    }
}

pub fn kind(claimed: &ClaimReplyClaimed) -> Kind {
    let own = format!("cmrn::card/{}@", claimed.card);
    match (
        &claimed.judges,
        claimed.pins.iter().any(|p| p.reference.starts_with(&own)),
    ) {
        (Some(_), _) => Kind::Gate,
        (None, true) => Kind::Work,
        (None, false) => Kind::Made,
    }
}

/// The branch a work card is worked on: `card/` and its id, with `%`, `.` and `~`
/// written `%25`, `%2E` and `%7E`, so every id the grammar allows makes a valid Git
/// ref, and the id reads back from it.
pub fn branch(card: &Id) -> String {
    let mut name = String::from("card/");
    for c in card.as_str().chars() {
        match c {
            '%' => name.push_str("%25"),
            '.' => name.push_str("%2E"),
            '~' => name.push_str("%7E"),
            c => name.push(c),
        }
    }
    name
}

fn dirty(dir: &Path) -> Result<bool, Error> {
    Ok(!git(dir, &["status", "--porcelain", "--untracked-files=all"])?.is_empty())
}

/// Step 3: puts the worktree on the commit the claim names and checks it.
pub fn check_out(
    dir: &Path,
    claimed: &ClaimReplyClaimed,
    base: &str,
    direct: bool,
) -> Result<Checkout, Error> {
    let detach = |commit: &str, scratch: bool| -> Result<Checkout, Error> {
        match scratch {
            true => {
                git(dir, &["checkout", "--quiet", "--detach", "--force", commit])?;
                git(dir, &["clean", "-fdq"])?;
            }
            false => {
                git(dir, &["checkout", "--quiet", "--detach", commit])?;
            }
        }
        Ok(Checkout::Detached {
            commit: commit.to_owned(),
        })
    };
    let checkout = match (kind(claimed), &claimed.judges, direct) {
        (Kind::Gate, Some(judges), _) => {
            let head = judged(judges).to_owned();
            git(dir, &["fetch", "--quiet", "origin", &head])?;
            detach(&head, true)?
        }
        (Kind::Work, _, false) => {
            let card: Id = claimed.card.parse().map_err(|why| Error::BadReply {
                operation: "claim",
                why,
            })?;
            let name = branch(&card);
            let here = git(dir, &["branch", "--show-current"])? == name;
            let local = holds(
                dir,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{name}"),
                ],
            )?;
            let remote = !git(dir, &["ls-remote", "--heads", "origin", &name])?.is_empty();
            match (here, dirty(dir)?) {
                (true, true) => {
                    git(dir, &["add", "--all"])?;
                    git(
                        dir,
                        &[
                            "commit",
                            "--quiet",
                            "-m",
                            "An earlier attempt was cut short; its changes, kept",
                        ],
                    )?;
                }
                (false, true) => {
                    return Err(Error::Input(format!(
                        "{} has uncommitted changes and is not on {name}",
                        dir.display()
                    )));
                }
                (true, false) | (false, false) => {}
            }
            match (here || local, remote) {
                (true, true) => {
                    if !here {
                        git(dir, &["checkout", "--quiet", &name])?;
                    }
                    git(dir, &["fetch", "--quiet", "origin", &name])?;
                    git(dir, &["merge", "--quiet", "--ff-only", "FETCH_HEAD"])?;
                }
                (true, false) => {
                    if !here {
                        git(dir, &["checkout", "--quiet", &name])?;
                    }
                }
                (false, true) => {
                    git(dir, &["fetch", "--quiet", "origin", &name])?;
                    git(dir, &["checkout", "--quiet", "-b", &name, "FETCH_HEAD"])?;
                }
                (false, false) => {
                    git(dir, &["checkout", "--quiet", "-b", &name, base])?;
                }
            }
            Checkout::Branch {
                name,
                base: base.to_owned(),
            }
        }
        (Kind::Work, _, true) | (Kind::Made, _, _) | (Kind::Gate, None, _) => detach(base, false)?,
    };
    if let Checkout::Detached { commit } = &checkout {
        let head = git(dir, &["rev-parse", "HEAD"])?;
        if head != *commit {
            return Err(Error::Input(format!(
                "HEAD is {head}, not the claim's {commit}"
            )));
        }
    }
    Ok(checkout)
}

/// The JSON Schema of the result a kind of card reports.
fn schema(kind: Kind) -> serde_json::Value {
    let summary = serde_json::json!({"type": "object", "additionalProperties": false,
        "required": ["summary"], "properties": {"summary": {"type": "string"}}});
    let ask = serde_json::json!({"type": "object", "additionalProperties": false,
        "required": ["ask"], "properties": {"ask": {"type": "string"}}});
    let verdict = serde_json::json!({"type": "object", "additionalProperties": false,
        "required": ["verdict", "findings"], "properties": {
            "verdict": {"enum": ["accept", "fix"]},
            "findings": {"type": "array", "items": {"type": "object", "additionalProperties": false,
                "required": ["row", "text"], "properties": {"row": {"type": "string"}, "text": {"type": "string"}}}}}});
    let result = serde_json::json!({"type": "object", "additionalProperties": false,
        "required": ["result"], "properties": {"result": {"enum": ["resume", "replace", "none"]}}});
    match kind {
        Kind::Work => serde_json::json!({"oneOf": [summary, ask]}),
        Kind::Gate => verdict,
        Kind::Made => serde_json::json!({"oneOf": [verdict, result, ask]}),
    }
}

/// Step 4: `.cm/` after the checkout, ignored through `info/exclude`, holding the
/// packet, the claim and the result's schema, and no result from an earlier run.
pub fn lay_out(dir: &Path, file: &ClaimFile, packet: &str) -> Result<(), Error> {
    let exclude = PathBuf::from(git(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "info/exclude",
        ],
    )?);
    let listed = std::fs::read_to_string(&exclude).unwrap_or_default();
    if !listed.lines().any(|line| line.trim() == ".cm/") {
        if let Some(parent) = exclude.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let mut out = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&exclude)
            .map_err(|e| Error::io(&exclude, e))?;
        let lead = match listed.is_empty() || listed.ends_with('\n') {
            true => "",
            false => "\n",
        };
        writeln!(out, "{lead}.cm/").map_err(|e| Error::io(&exclude, e))?;
    }
    if !holds(dir, &["check-ignore", "-q", ".cm/"])? {
        return Err(Error::Input(
            "Git does not ignore .cm/ after info/exclude names it".to_owned(),
        ));
    }
    let cm = dir.join(".cm");
    std::fs::create_dir_all(&cm).map_err(|e| Error::io(&cm, e))?;
    let put = |name: &str, text: String| {
        let path = dir.join(name);
        std::fs::write(&path, text).map_err(|e| Error::io(&path, e))
    };
    put(PACKET, packet.to_owned())?;
    put(CLAIM, pretty(file)?)?;
    put(SCHEMA, pretty(&schema(file.kind))?)?;
    let result = dir.join(RESULT);
    match std::fs::remove_file(&result) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(&result, e)),
    }
}

fn pretty(value: &impl Serialize) -> Result<String, Error> {
    let mut text = serde_json::to_string_pretty(value).map_err(|e| Error::Input(e.to_string()))?;
    text.push('\n');
    Ok(text)
}

/// Commits whatever the worker left uncommitted, with `message`. Whether it made one.
pub fn commit_all(dir: &Path, message: &str) -> Result<bool, Error> {
    if !dirty(dir)? {
        return Ok(false);
    }
    git(dir, &["add", "--all"])?;
    git(dir, &["commit", "--quiet", "-m", message])?;
    Ok(true)
}

/// A change's patch id: `git diff -U0 <merge base>...<head> | git patch-id --verbatim`,
/// the diff's bytes passed through untouched, since white space is part of the change.
pub fn patch_id(dir: &Path, base: &str, head: &str) -> Result<String, Error> {
    let failed = |command: &str, why: String| Error::Tool {
        command: command.to_owned(),
        why,
    };
    let range = format!("{base}...{head}");
    let diff = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["diff", "-U0", &range])
        .output()
        .map_err(|e| failed("git diff", e.to_string()))?;
    if !diff.status.success() {
        return Err(failed(
            &format!("git diff -U0 {range}"),
            String::from_utf8_lossy(&diff.stderr).trim().to_owned(),
        ));
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["patch-id", "--verbatim"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| failed("git patch-id", e.to_string()))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&diff.stdout)
            .map_err(|e| failed("git patch-id", e.to_string()))?;
    }
    let out = child
        .wait_with_output()
        .map_err(|e| failed("git patch-id", e.to_string()))?;
    if !out.status.success() {
        return Err(failed(
            "git patch-id --verbatim",
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .map(str::to_owned)
        .ok_or(Error::Input(format!("no change between {base} and {head}")))
}

/// `gh` run in the worktree, so it reads the repository from the worktree's remote.
pub fn gh(dir: &Path, args: &[&str]) -> Result<String, Error> {
    let out = Command::new("gh")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| Error::Tool {
            command: format!("gh {}", args.join(" ")),
            why: e.to_string(),
        })?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned()),
        false => Err(Error::Tool {
            command: format!("gh {}", args.join(" ")),
            why: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        }),
    }
}

/// The process ids of every running `cargo` and `rustc` whose working directory is
/// inside `dir`, or why that could not be told. A process whose working directory cannot
/// be read is an unknown, not a no, unless it has exited meanwhile.
fn builds_inside(dir: &Path) -> Result<Vec<String>, String> {
    let dir = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    let run = |program: &str, args: &[&str]| {
        Command::new(program)
            .args(args)
            .output()
            .map_err(|e| format!("{program}: {e}"))
    };
    let mut inside = Vec::new();
    for name in ["cargo", "rustc"] {
        let out = run("pgrep", &["-x", name])?;
        match out.status.code() {
            Some(0) | Some(1) => {}
            _ => {
                return Err(format!(
                    "pgrep -x {name} failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
        }
        for pid in String::from_utf8_lossy(&out.stdout).split_whitespace() {
            let cwd = match std::fs::read_link(format!("/proc/{pid}/cwd")) {
                Ok(cwd) => cwd,
                Err(_) => {
                    let out = run("lsof", &["-a", "-p", pid, "-d", "cwd", "-Fn"])?;
                    let text = String::from_utf8_lossy(&out.stdout).into_owned();
                    match text.lines().find_map(|l| l.strip_prefix('n')) {
                        Some(path) => PathBuf::from(path),
                        None => {
                            let alive = run("ps", &["-p", pid, "-o", "pid="])?;
                            match alive.status.code() {
                                Some(1) => continue,
                                _ => {
                                    return Err(format!(
                                        "the working directory of {name} process {pid} cannot be read"
                                    ));
                                }
                            }
                        }
                    }
                }
            };
            if cwd.starts_with(&dir) {
                inside.push(pid.to_owned());
            }
        }
    }
    Ok(inside)
}

/// Cleanup before a report that ends the claim: deletes each reap path the claim file
/// recorded, only when every condition holds, the lease read on `clock` again just
/// before each delete. Otherwise one `reap-skipped:` line, and nothing deleted. Neither
/// changes the report.
pub fn reap(dir: &Path, file: &ClaimFile, clock: impl Fn() -> u64) {
    if file.reap.is_empty() {
        return;
    }
    let skip = |why: String| eprintln!("reap-skipped: {why}");
    let lapsed = || file.lease_until.is_some_and(|end| end <= clock());
    let lapse = "the claim's lease has ended by this machine's clock";
    if lapsed() {
        return skip(lapse.to_owned());
    }
    match builds_inside(dir) {
        Ok(pids) if pids.is_empty() => {}
        Ok(pids) => {
            return skip(format!(
                "cargo or rustc runs inside the worktree: {}",
                pids.join(" ")
            ));
        }
        Err(why) => return skip(format!("could not tell whether a build runs there: {why}")),
    }
    for path in &file.reap {
        let full = dir.join(path);
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                skip(format!("{path}: {e}"));
                continue;
            }
        };
        if !meta.is_dir() || meta.file_type().is_symlink() {
            skip(format!("{path} is not a real directory"));
            continue;
        }
        if let Err(why) = reapable(dir, path) {
            skip(why.to_string());
            continue;
        }
        let now = ClaimFile::read(dir)
            .ok()
            .map(|f| serde_json::to_value(f).ok());
        if now != Some(serde_json::to_value(file).ok()) {
            return skip(format!("{CLAIM} changed while cleaning up"));
        }
        if lapsed() {
            return skip(lapse.to_owned());
        }
        if let Err(e) = std::fs::remove_dir_all(&full) {
            eprintln!("reap-failed: {path}: {e}");
        }
    }
}

/// Keeps a report that never reached the API, and leaves `.cm/result.json` in place.
pub fn keep_unsent(
    dir: &Path,
    route: &str,
    file: &ClaimFile,
    body: &impl Serialize,
) -> Result<(), Error> {
    let unsent = serde_json::json!({
        "route": route,
        "epoch": file.epoch,
        "lane": file.lane,
        "claim": file.claim,
        "launch": file.launch,
        "body": body,
    });
    let cm = dir.join(".cm");
    std::fs::create_dir_all(&cm).map_err(|e| Error::io(&cm, e))?;
    let path = dir.join(UNSENT);
    let text = serde_json::to_string_pretty(&unsent).map_err(|e| Error::Input(e.to_string()))?;
    std::fs::write(&path, text).map_err(|e| Error::io(&path, e))
}

#[cfg(test)]
mod tests {
    use super::{Checkout, ClaimFile, Kind, branch, patch_id, reap, reapable};
    use crate::git::git;
    use std::process::Command;

    fn sh(cwd: &std::path::Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .current_dir(cwd)
                .args(args)
                .status()
                .unwrap()
                .success()
        );
    }

    fn repository() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().to_path_buf();
        sh(&work, &["init", "-q", "-b", "main"]);
        sh(&work, &["config", "user.email", "t@example.invalid"]);
        sh(&work, &["config", "user.name", "t"]);
        std::fs::write(work.join(".gitignore"), "/target/\n").unwrap();
        std::fs::write(work.join("a.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n").unwrap();
        sh(&work, &["add", "."]);
        sh(&work, &["commit", "-q", "-m", "base"]);
        (dir, work)
    }

    #[test]
    fn a_reap_path_must_be_an_ignored_folder_inside_the_worktree() {
        let (_dir, work) = repository();
        assert!(reapable(&work, "target").is_ok());
        for bad in [
            "/tmp", "../x", "./target", ".git/x", ".cm/x", "a.txt", "src", "",
        ] {
            assert!(reapable(&work, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_patch_id_ignores_a_neighbouring_base_change_and_sees_a_space() {
        let (_dir, work) = repository();
        let base = git(&work, &["rev-parse", "HEAD"]).unwrap();
        sh(&work, &["checkout", "-q", "-b", "card"]);
        std::fs::write(work.join("a.txt"), "1\n2\n3\n4\n5\n6\nseven\n8\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "card"]);
        let first = patch_id(&work, &base, "HEAD").unwrap();
        sh(&work, &["checkout", "-q", "main"]);
        std::fs::write(work.join("a.txt"), "1\n2\n3\n4\nfive\n6\n7\n8\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "beside"]);
        sh(&work, &["checkout", "-q", "card"]);
        sh(&work, &["merge", "-q", "--no-edit", "main"]);
        let merged_base = git(&work, &["rev-parse", "main"]).unwrap();
        assert_eq!(patch_id(&work, &merged_base, "HEAD").unwrap(), first);
        sh(&work, &["checkout", "-q", "-b", "spaced", &base]);
        std::fs::write(work.join("a.txt"), "1\n2\n3\n4\n5\n6\nse ven\n8\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "spaced"]);
        assert_ne!(patch_id(&work, &base, "HEAD").unwrap(), first);
    }

    #[test]
    fn a_trailing_space_on_the_last_added_line_is_a_new_patch_id() {
        let (_dir, work) = repository();
        let base = git(&work, &["rev-parse", "HEAD"]).unwrap();
        let mut ids = Vec::new();
        for (branch, last) in [("plain", "eight\n"), ("spaced", "eight \n")] {
            sh(&work, &["checkout", "-q", "-b", branch, &base]);
            std::fs::write(work.join("a.txt"), format!("1\n2\n3\n4\n5\n6\n7\n{last}")).unwrap();
            sh(&work, &["commit", "-q", "-am", branch]);
            ids.push(patch_id(&work, &base, "HEAD").unwrap());
        }
        assert_ne!(ids[0], ids[1]);
    }

    fn card_of(name: &str) -> Option<String> {
        let mut rest = name.strip_prefix("card/")?;
        let mut id = String::new();
        while let Some(c) = rest.chars().next() {
            match (c, rest.get(..3)) {
                ('%', Some("%25")) => id.push('%'),
                ('%', Some("%2E")) => id.push('.'),
                ('%', Some("%7E")) => id.push('~'),
                ('%', _) => return None,
                (c, _) => id.push(c),
            }
            rest = &rest[if c == '%' { 3 } else { c.len_utf8() }..];
        }
        Some(id)
    }

    #[test]
    fn every_card_id_makes_a_valid_branch_that_reads_back() {
        for id in ["task~1", "a..b", "x.lock", "y.", "card-1_x", "c~1~review~2"] {
            let name = branch(&id.parse().unwrap());
            let valid = Command::new("git")
                .args(["check-ref-format", "--branch", &name])
                .output()
                .unwrap();
            assert!(valid.status.success(), "{id} made {name}");
            assert_eq!(card_of(&name).as_deref(), Some(id));
        }
    }

    #[test]
    fn the_lease_is_read_again_just_before_a_delete() {
        let (_dir, work) = repository();
        std::fs::create_dir_all(work.join("target/debug")).unwrap();
        let file = ClaimFile {
            epoch: "demo".parse().unwrap(),
            lane: "review".parse().unwrap(),
            card: "card-1".to_owned(),
            claim: "claim-1".to_owned(),
            launch: "launch-1".parse().unwrap(),
            generation: 1,
            lease_until: Some(100),
            kind: Kind::Gate,
            checkout: Checkout::Detached {
                commit: git(&work, &["rev-parse", "HEAD"]).unwrap(),
            },
            pins: Vec::new(),
            judges: None,
            reap: vec!["target".to_owned()],
        };
        std::fs::create_dir_all(work.join(".cm")).unwrap();
        std::fs::write(
            work.join(".cm/claim.json"),
            serde_json::to_string(&file).unwrap(),
        )
        .unwrap();
        let calls = std::cell::Cell::new(0u64);
        reap(&work, &file, || {
            calls.set(calls.get() + 1);
            match calls.get() {
                1 => 50,
                _ => 150,
            }
        });
        assert!(calls.get() >= 2, "the lease was read once");
        assert!(
            work.join("target/debug").exists(),
            "deleted after the lease ended"
        );
        reap(&work, &file, || 50);
        assert!(!work.join("target").exists(), "a live lease deletes it");
    }
}
