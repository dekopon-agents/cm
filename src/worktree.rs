//! A worker's worktree: what `cm claim --worktree` lays out before the work, and what
//! `cm submit`, `cm verdict`, `cm bug-result`, `cm ask` and `cm release` do with it
//! when they report, so a worker never computes a patch id or checks a commit by hand.
//!
//! One folder holds one lane's newest claim, in `.cm/claim.json`. A report given a
//! `--launch` that file was not written for does nothing.

use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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
    if !git(dir, &["--literal-pathspecs", "ls-files", "--", path])?.is_empty() {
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

/// Whether the worktree differs from `HEAD`. A tracked file on disk whose index entry
/// tells Git not to look at it (assume-unchanged or skip-worktree) is refused, since
/// neither `status` nor `add` would see an edit to it; one not on disk is a sparse
/// checkout's and is left alone.
fn dirty(dir: &Path) -> Result<bool, Error> {
    let entries = git(dir, &["ls-files", "-v", "-z"])?;
    let hidden: Vec<&str> = entries
        .split('\0')
        .filter_map(|e| e.split_once(' '))
        .filter(|(tag, _)| *tag == "S" || tag.chars().all(|c| c.is_ascii_lowercase()))
        .filter(|(_, path)| dir.join(path).symlink_metadata().is_ok())
        .map(|(_, path)| path)
        .collect();
    if !hidden.is_empty() {
        return Err(Error::Input(format!(
            "Git is told not to look at {}: clear it with `git update-index --no-assume-unchanged --no-skip-worktree -- <path>`",
            hidden.join(", ")
        )));
    }
    let status = [
        "-c",
        "core.fsmonitor=false",
        "status",
        "--porcelain",
        "--untracked-files=all",
    ];
    Ok(!git(dir, &status)?.is_empty())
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
            let remote = crate::git::remote_has(dir, &name)?;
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
                    let tip = crate::git::remote_tip(dir, &name)?;
                    git(dir, &["merge", "--quiet", "--ff-only", &tip])?;
                }
                (true, false) => {
                    if !here {
                        git(dir, &["checkout", "--quiet", &name])?;
                    }
                }
                (false, true) => {
                    let tip = crate::git::remote_tip(dir, &name)?;
                    git(dir, &["checkout", "--quiet", "-b", &name, &tip])?;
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
/// the diff's bytes passed through untouched, since white space is part of the change,
/// and the stored bytes diffed, never a `textconv` or external driver's view of them.
pub fn patch_id(dir: &Path, base: &str, head: &str) -> Result<String, Error> {
    let failed = |command: &str, why: String| Error::Tool {
        command: command.to_owned(),
        why,
    };
    let range = format!("{base}...{head}");
    let diff = crate::git::command(dir)
        .args(["diff", "--no-textconv", "--no-ext-diff", "-U0", &range])
        .output()
        .map_err(|e| failed("git diff", e.to_string()))?;
    if !diff.status.success() {
        return Err(failed(
            &format!("git diff -U0 {range}"),
            String::from_utf8_lossy(&diff.stderr).trim().to_owned(),
        ));
    }
    let mut child = crate::git::command(dir)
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

/// How long one probe of the process table may take before its answer counts as unknown.
const PROBE_PATIENCE: Duration = Duration::from_secs(10);

/// One run of a probe of the process table. One deadline, [`PROBE_PATIENCE`], covers its
/// exit and the end of both its pipes; a probe killed for lateness is not waited on. Err is
/// the reason cleanup could not tell, ready to follow `could not tell whether a build runs
/// there: `.
fn probe(program: &str, args: &[&str]) -> Result<Output, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{program}: {e}"))?;
    let (sender, read) = std::sync::mpsc::channel();
    let drain = |which: usize, pipe: Option<Box<dyn Read + Send>>| {
        let sender = sender.clone();
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let done = match pipe {
                Some(mut pipe) => pipe.read_to_end(&mut bytes).map(|_| bytes),
                None => Ok(bytes),
            };
            let _ = sender.send((which, done));
        });
    };
    drain(
        0,
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    drain(
        1,
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + PROBE_PATIENCE;
    let late = |mut child: std::process::Child| {
        let _ = child.kill();
        let _ = child.try_wait();
        format!(
            "{program} gave no answer in {} seconds",
            PROBE_PATIENCE.as_secs()
        )
    };
    let status = loop {
        match child.try_wait().map_err(|e| format!("{program}: {e}"))? {
            Some(status) => break status,
            None if Instant::now() >= deadline => return Err(late(child)),
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let mut pipes: [Option<Vec<u8>>; 2] = [None, None];
    while pipes.iter().any(Option::is_none) {
        let left = deadline.saturating_duration_since(Instant::now());
        match read.recv_timeout(left) {
            Ok((which, Ok(bytes))) => pipes[which] = Some(bytes),
            Ok((_, Err(e))) => return Err(format!("{program}: its output could not be read: {e}")),
            Err(_) => return Err(late(child)),
        }
    }
    let [Some(stdout), Some(stderr)] = pipes else {
        return Err(format!("{program}: its output could not be read"));
    };
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// What cm can know about one process's working directory. There is no third answer:
/// anything else is unknown, and unknown skips the delete.
#[derive(Debug, PartialEq, Eq)]
enum Cwd {
    /// Canonical, an existing directory, and by device and inode the process's own.
    At(PathBuf),
    /// Proof that the process no longer exists.
    Gone,
}

/// A directory by what it is, not by what it is called: its device and inode.
fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_dir)
        .map(|m| (m.dev(), m.ino()))
}

/// `path`, canonical, when it is the directory `truth` names.
fn verified(path: &Path, truth: Option<(u64, u64)>) -> Option<PathBuf> {
    let cwd = std::fs::canonicalize(path).ok()?;
    (truth.is_some() && identity(&cwd) == truth).then_some(cwd)
}

fn unreadable(name: &str, pid: &str) -> String {
    format!("the working directory of {name} process {pid} cannot be read")
}

/// The one way cm reads a process's working directory. Where `/proc` is the process
/// table, the link's text names a path, and the kernel's link, followed, says whether that
/// path is the process's directory.
#[cfg(target_os = "linux")]
fn cwd_of(name: &str, pid: &str) -> Result<Cwd, String> {
    let proc = PathBuf::from(format!("/proc/{pid}"));
    let link = proc.join("cwd");
    match std::fs::read_link(&link) {
        Ok(text) => verified(&text, identity(&link))
            .map(Cwd::At)
            .ok_or_else(|| unreadable(name, pid)),
        Err(_) => match std::fs::symlink_metadata(&proc) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Cwd::Gone),
            Ok(_) | Err(_) => Err(unreadable(name, pid)),
        },
    }
}

/// The one way cm reads a process's working directory. Elsewhere `lsof` must answer in
/// full with one path, and the device and inode it gives beside it must be that path's;
/// otherwise `ps` may prove the process gone.
#[cfg(not(target_os = "linux"))]
fn cwd_of(name: &str, pid: &str) -> Result<Cwd, String> {
    let out = probe("lsof", &["-a", "-p", pid, "-d", "cwd", "-FDin"])?;
    if out.status.success() {
        let field = |tag: u8| -> Vec<&[u8]> {
            out.stdout
                .split(|b| *b == b'\n')
                .filter_map(|line| line.strip_prefix(&[tag]))
                .collect()
        };
        let text = |v: &[u8]| std::str::from_utf8(v).ok().map(str::to_owned);
        if let ([path], [device], [inode]) = (&field(b'n')[..], &field(b'D')[..], &field(b'i')[..])
        {
            let device =
                text(device).and_then(|d| u64::from_str_radix(d.strip_prefix("0x")?, 16).ok());
            let inode = text(inode).and_then(|i| i.parse::<u64>().ok());
            let truth = device.zip(inode);
            if let Some(cwd) = text(path).and_then(|p| verified(Path::new(&p), truth)) {
                return Ok(Cwd::At(cwd));
            }
        }
    }
    let alive = probe("ps", &["-p", pid, "-o", "pid="])?;
    match (
        alive.status.code(),
        alive.stdout.is_empty() && alive.stderr.is_empty(),
    ) {
        (Some(1), true) => Ok(Cwd::Gone),
        _ => Err(unreadable(name, pid)),
    }
}

/// `pgrep` leaves out its own ancestors on the BSDs unless it is given `-a`; procps gives
/// `-a` another meaning and leaves out only itself.
#[cfg(target_os = "linux")]
const PGREP: &[&str] = &["-x"];
#[cfg(not(target_os = "linux"))]
const PGREP: &[&str] = &["-a", "-x"];

/// The process ids `pgrep` gives for `name`: exit 1 with nothing printed on either stream
/// is none; exit 0 with only process ids, and nothing on standard error, is those.
/// Anything else is unknown.
fn listed(name: &str) -> Result<Vec<String>, String> {
    let mut args = PGREP.to_vec();
    args.push(name);
    let out = probe("pgrep", &args)?;
    let text = String::from_utf8_lossy(&out.stdout);
    let pids: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
    let ids = pids
        .iter()
        .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    let quiet = out.stderr.is_empty();
    match (out.status.code(), pids.is_empty(), ids && quiet) {
        (Some(1), true, true) => Ok(pids),
        (Some(0), false, true) => Ok(pids),
        (Some(0 | 1), _, _) => Err(format!(
            "pgrep -x {name} gave an answer that cannot be read: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        _ => Err(format!(
            "pgrep -x {name} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// Every running `cargo` and `rustc` whose working directory is inside `dir`: `dir`, by
/// device and inode, is that directory or one of its ancestors, whatever either is called.
/// Err: could not tell.
fn builds_inside(dir: &Path) -> Result<Vec<String>, String> {
    let dir = identity(dir).ok_or(format!("{} is not a directory", dir.display()))?;
    let mut inside = Vec::new();
    for name in ["cargo", "rustc"] {
        for pid in listed(name)? {
            match cwd_of(name, &pid)? {
                Cwd::At(cwd) if cwd.ancestors().any(|a| identity(a) == Some(dir)) => {
                    inside.push(pid);
                }
                Cwd::At(_) | Cwd::Gone => {}
            }
        }
    }
    Ok(inside)
}

/// What the gate before one path's delete answers.
#[derive(Debug, PartialEq, Eq)]
enum Reap {
    Delete,
    /// The path is not there: nothing to do, and nothing to say.
    Missing,
    /// This path is skipped, with the reason; the next is still tried.
    Skip(String),
    /// A reason that holds for the whole folder: nothing more is deleted.
    Stop(String),
}

/// The one gate before each delete: the path's own rules, read without following it;
/// no build inside; the lease on `clock`; and `.cm/claim.json` still the one read.
fn may_reap(dir: &Path, file: &ClaimFile, path: &str, clock: &impl Fn() -> u64) -> Reap {
    let full = dir.join(path);
    let meta = match std::fs::symlink_metadata(&full) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Reap::Missing,
        Err(e) => return Reap::Skip(format!("{path}: {e}")),
    };
    if !meta.is_dir() || meta.file_type().is_symlink() {
        return Reap::Skip(format!("{path} is not a real directory"));
    }
    if let Err(why) = reapable(dir, path) {
        return Reap::Skip(why.to_string());
    }
    match builds_inside(dir) {
        Ok(pids) if pids.is_empty() => {}
        Ok(pids) => {
            return Reap::Stop(format!(
                "cargo or rustc runs inside the worktree: {}",
                pids.join(" ")
            ));
        }
        Err(why) => {
            return Reap::Stop(format!("could not tell whether a build runs there: {why}"));
        }
    }
    if file.lease_until.is_some_and(|end| end <= clock()) {
        return Reap::Stop("the claim's lease has ended by this machine's clock".to_owned());
    }
    let now = ClaimFile::read(dir)
        .ok()
        .and_then(|f| serde_json::to_value(f).ok());
    match now.is_some() && now == serde_json::to_value(file).ok() {
        true => Reap::Delete,
        false => Reap::Stop(format!("{CLAIM} changed while cleaning up")),
    }
}

/// Cleanup before a report that ends the claim: each reap path the claim file recorded
/// is deleted only when [`may_reap`] says so, asked again for every path. Each refusal
/// prints one `reap-skipped:` line. Neither changes the report.
pub fn reap(dir: &Path, file: &ClaimFile, clock: impl Fn() -> u64) {
    if file.reap.is_empty() {
        return;
    }
    for path in &file.reap {
        match may_reap(dir, file, path, &clock) {
            Reap::Delete => {
                if let Err(e) = std::fs::remove_dir_all(dir.join(path)) {
                    eprintln!("reap-failed: {path}: {e}");
                }
            }
            Reap::Missing => {}
            Reap::Skip(why) => eprintln!("reap-skipped: {why}"),
            Reap::Stop(why) => return eprintln!("reap-skipped: {why}"),
        }
    }
}

/// Whose token a report goes with: the lane's worker's, or the runner's, which may give
/// back a claim whose start it recorded. An unsent report keeps it, so it is sent again
/// with the same token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Signer {
    Lane,
    Run,
}

/// Keeps a report that never reached the API, with whose token it goes, and leaves `.cm/result.json` in place.
pub fn keep_unsent(
    dir: &Path,
    route: &str,
    signer: Signer,
    file: &ClaimFile,
    body: &impl Serialize,
) -> Result<(), Error> {
    let unsent = serde_json::json!({
        "route": route,
        "signer": signer,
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
    use super::{
        Checkout, ClaimFile, Kind, Signer, UNSENT, branch, commit_all, keep_unsent, patch_id, reap,
        reapable,
    };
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

    #[test]
    fn an_edit_git_is_told_not_to_look_at_is_refused_not_left_out() {
        for bit in ["--assume-unchanged", "--skip-worktree"] {
            let (_dir, work) = repository();
            sh(&work, &["update-index", bit, "a.txt"]);
            std::fs::write(work.join("a.txt"), "edited\n").unwrap();
            let refused = commit_all(&work, "work").unwrap_err().to_string();
            assert!(refused.contains("a.txt"), "{bit}: {refused}");
        }
        let (_dir, work) = repository();
        sh(&work, &["update-index", "--skip-worktree", "a.txt"]);
        std::fs::remove_file(work.join("a.txt")).unwrap();
        assert!(
            !commit_all(&work, "work").unwrap(),
            "a sparse entry is left alone"
        );
    }

    #[test]
    fn the_patch_id_reads_no_textconv_driver() {
        let (_dir, work) = repository();
        let base = git(&work, &["rev-parse", "HEAD"]).unwrap();
        std::fs::write(work.join(".git/info/attributes"), "*.txt diff=one\n").unwrap();
        sh(
            &work,
            &["config", "diff.one.textconv", "sed s/[0-9a-z]*/x/"],
        );
        let mut ids = Vec::new();
        for (branch, line) in [("a", "seven"), ("b", "eleven")] {
            sh(&work, &["checkout", "-q", "-b", branch, &base]);
            std::fs::write(work.join("a.txt"), format!("1\n2\n3\n4\n5\n6\n{line}\n8\n")).unwrap();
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

    fn claim_file(work: &std::path::Path, reap: &[&str]) -> ClaimFile {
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
                commit: git(work, &["rev-parse", "HEAD"]).unwrap(),
            },
            pins: Vec::new(),
            judges: None,
            reap: reap.iter().map(|p| (*p).to_owned()).collect(),
        };
        std::fs::create_dir_all(work.join(".cm")).unwrap();
        std::fs::write(
            work.join(".cm/claim.json"),
            serde_json::to_string(&file).unwrap(),
        )
        .unwrap();
        file
    }

    #[test]
    fn the_lease_is_read_again_before_each_delete() {
        let (_dir, work) = repository();
        std::fs::write(work.join(".gitignore"), "/target/\n/out/\n").unwrap();
        for path in ["target/debug", "out/x"] {
            std::fs::create_dir_all(work.join(path)).unwrap();
        }
        let file = claim_file(&work, &["target", "out"]);
        let calls = std::cell::Cell::new(0u64);
        reap(&work, &file, || {
            calls.set(calls.get() + 1);
            match calls.get() {
                1 => 50,
                _ => 150,
            }
        });
        assert!(!work.join("target").exists(), "a live lease deletes it");
        assert!(work.join("out/x").exists(), "deleted after the lease ended");
    }

    #[test]
    fn an_unsent_report_keeps_whose_token_it_goes_with() {
        let (_dir, work) = repository();
        let file = claim_file(&work, &[]);
        let mut kept = Vec::new();
        for signer in [Signer::Run, Signer::Lane] {
            keep_unsent(
                &work,
                "release",
                signer,
                &file,
                &serde_json::json!({"reason": "r"}),
            )
            .unwrap();
            let text = std::fs::read_to_string(work.join(UNSENT)).unwrap();
            kept.push(serde_json::from_str::<serde_json::Value>(&text).unwrap());
        }
        assert_eq!(kept[0]["signer"], "run");
        assert_eq!(kept[1]["signer"], "lane");
        assert_eq!(kept[0]["body"], kept[1]["body"]);
    }
}
