//! A worker's worktree: what `cm claim --worktree` lays out before the work, and what
//! `cm submit`, `cm verdict`, `cm bug-result`, `cm ask` and `cm release` do with it
//! when they report, so a worker never computes a patch id or checks a commit by hand.
//!
//! One folder holds one lane's newest claim, in `.cm/claim.json`. A report given a
//! `--launch` that file was not written for does nothing.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api::types::{CardKind, Pin, RevisionBody, Target, TargetBase};
use crate::error::Error;
use crate::git::{Oid, git, holds};
use crate::id::{Id, same};
use crate::spawn::{Class, Mode, Spec};

pub const CLAIM: &str = ".cm/claim.json";
pub const UNSENT: &str = ".cm/unsent.json";
pub const PACKET: &str = ".cm/packet.md";
const SCHEMA: &str = ".cm/result.schema.json";
pub const RESULT: &str = ".cm/result.json";
pub(crate) const MERGE: &str = "merge";

/// The claim a worktree holds: what cm itself knows (the epoch, lane and launch, the reap
/// paths, main's tip when it claimed, and the caller's word that the repository takes no
/// pull requests), and the reply's own fields in the document's types. Where the worktree
/// is put, and what a report may send, is read from these alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimFile {
    pub epoch: Id,
    pub lane: Id,
    pub launch: Id,
    pub reap: Vec<String>,
    /// Main's tip as cm fetched it for the claim: where a direct work card and a bug card are
    /// put, and what a commit named for a work card must be beyond. Never a preflight's base;
    /// on a repeated work claim, its client base, which is the tip its first request sent.
    pub tip: Oid,
    pub direct: bool,
    pub card: String,
    pub claim: String,
    pub card_kind: CardKind,
    pub generation: u64,
    pub lease_until: Option<u64>,
    pub target: Option<Target>,
    pub judges: Option<RevisionBody>,
    pub pins: Vec<Pin>,
    /// A preflight claimed before cloning reads main's tip if the claim had no base.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) preflight_at_tip: bool,
    /// The remote branch tip a merge claim may fast-forward.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) merge_start: Option<Oid>,
}

/// Where a claim puts the worktree.
pub enum Place<'a> {
    /// A work card in a repository that takes pull requests: on the target's branch.
    Branch {
        target: &'a Target,
        /// The first merge in a resolution's first-parent history has this parent.
        accepted: Option<Oid>,
    },
    /// `HEAD` detached at this commit; a scratch worktree is reset there.
    Detached { commit: Oid, scratch: bool },
}

impl ClaimFile {
    pub fn read(dir: &Path) -> Result<Self, Error> {
        let path = dir.join(CLAIM);
        let text = std::fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        crate::strict::from_slice(text.as_bytes())
            .map_err(|e| Error::Input(format!("{}: {e}", path.display())))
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

    /// `HEAD`'s commit, while the folder is still this claim's: after each read the claim
    /// file there, read again, must name this launch, claim and generation.
    pub fn head(&self, dir: &Path) -> Result<Oid, Error> {
        let head = crate::git::head(dir)?;
        match Self::read(dir) {
            Ok(now)
                if now.launch == self.launch
                    && now.claim == self.claim
                    && now.generation == self.generation =>
            {
                Ok(head)
            }
            Ok(_) | Err(_) => Err(Error::Stale(format!(
                "{} no longer names claim {} of launch {}: a later claim holds this folder, so cm leaves it as it is",
                dir.join(CLAIM).display(),
                self.claim,
                self.launch
            ))),
        }
    }

    /// Work cards use the target branch, at the accepted head for a merge claim, or main's
    /// tip with `--direct`. A preflight uses the target base or main's tip when claimed before
    /// cloning without a base. Reviews and ship claims use the head they judge. Bug cards use
    /// main's tip.
    pub fn place(&self) -> Result<Place<'_>, Error> {
        let lacks = |what: &str| Error::BadReply {
            operation: "claim",
            why: format!("a {} card's claim names no {what}", self.card_kind),
        };
        let target = || self.target.as_ref().ok_or_else(|| lacks("target"));
        match (self.card_kind, self.direct) {
            (CardKind::Work, direct) if same(self.lane.as_str(), MERGE) => {
                if direct {
                    return Err(Error::Input(
                        "a merge claim needs a pull request branch".to_owned(),
                    ));
                }
                let target = target()?;
                let Some(TargetBase::AcceptedBase(base)) = &target.base else {
                    return Err(lacks("accepted head"));
                };
                Ok(Place::Branch {
                    target,
                    accepted: Some(replied(&base.commit, "accepted head")?),
                })
            }
            (CardKind::Work, false) => Ok(Place::Branch {
                target: target()?,
                accepted: None,
            }),
            (CardKind::Work, true) | (CardKind::Bug, _) => Ok(Place::Detached {
                commit: self.tip.clone(),
                scratch: false,
            }),
            (CardKind::Preflight, _) => {
                let target = target()?;
                let commit = if self.preflight_at_tip && target.base.is_none() {
                    self.tip.clone()
                } else {
                    based(target)?
                };
                Ok(Place::Detached {
                    commit,
                    scratch: true,
                })
            }
            (CardKind::Review | CardKind::Ship, _) => {
                let text = match self
                    .judges
                    .as_ref()
                    .ok_or_else(|| lacks("judged revision"))?
                {
                    RevisionBody::PullBody(pull) => &pull.head,
                    RevisionBody::CommitBody(commit) => &commit.commit,
                };
                Ok(Place::Detached {
                    commit: replied(text, "judged commit")?,
                    scratch: true,
                })
            }
        }
    }
}

/// The commit the target's work starts from, whether a preflight read it or a client gave it.
fn based(target: &Target) -> Result<Oid, Error> {
    let commit = match target.base.as_ref().ok_or(Error::BadReply {
        operation: "claim",
        why: "the claim's target names no base".to_owned(),
    })? {
        TargetBase::AcceptedBase(base) => &base.commit,
        TargetBase::PreflightBase(base) => &base.commit,
        TargetBase::ClientBase(base) => &base.commit,
    };
    replied(commit, "base")
}

/// A commit the reply names, which must read as a full object id before Git sees it.
fn replied(text: &str, what: &str) -> Result<Oid, Error> {
    Oid::parse(text).map_err(|why| Error::BadReply {
        operation: "claim",
        why: format!("the {what}: {why}"),
    })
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
    if !crate::git::literal(dir, &["ls-files", "-z", "--", path])?.is_empty() {
        return bad("it holds a tracked file");
    }
    if !crate::git::ignored(dir, path)? {
        return bad("Git does not ignore it as a folder");
    }
    Ok(())
}

/// No report is waiting in the worktree to be sent: until it is, nothing else is claimed or
/// reported there.
pub fn waiting(dir: &Path) -> Result<(), Error> {
    let unsent = dir.join(UNSENT);
    match unsent.exists() {
        false => Ok(()),
        true => Err(Error::Input(format!(
            "{} holds a report that never reached the API: send it with `cm work --resend --worktree {}` first",
            unsent.display(),
            dir.display()
        ))),
    }
}

/// Before anything is claimed: the worktree is a checkout's top, no report is waiting to
/// be sent, and every reap path meets the rules.
pub fn ready(dir: &Path, reap: &[String]) -> Result<(), Error> {
    crate::git::top(dir)?;
    waiting(dir)?;
    reap.iter().try_for_each(|path| reapable(dir, path))
}

/// Whether the worktree differs from `HEAD`. An unresolved conflict is refused, and so is
/// a tracked file on disk whose index entry tells Git not to look at it (assume-unchanged
/// or skip-worktree), since neither `status` nor `add` would see an edit to it; one not on
/// disk is a sparse checkout's and is left alone. Paths are read as bytes.
fn dirty(dir: &Path) -> Result<bool, Error> {
    let entries = crate::git::bytes(dir, &["ls-files", "-v", "-z"])?;
    let tagged: Vec<(&[u8], &OsStr)> = entries
        .split(|b| *b == 0)
        .filter_map(|e| {
            let space = e.iter().position(|b| *b == b' ')?;
            Some((&e[..space], OsStr::from_bytes(&e[space + 1..])))
        })
        .collect();
    let named = |pick: &dyn Fn(&[u8], &OsStr) -> bool| -> Vec<String> {
        tagged
            .iter()
            .filter(|(tag, path)| pick(tag, path))
            .map(|(_, path)| path.to_string_lossy().into_owned())
            .collect()
    };
    let conflicted = named(&|tag, _| tag == b"M");
    if !conflicted.is_empty() {
        return Err(Error::Input(format!(
            "a conflict is not resolved in {}: finish or abort it first",
            conflicted.join(", ")
        )));
    }
    let hidden = named(&|tag, path| {
        (tag == b"S" || tag.iter().all(u8::is_ascii_lowercase))
            && dir.join(path).symlink_metadata().is_ok()
    });
    if !hidden.is_empty() {
        return Err(Error::Input(format!(
            "Git is told not to look at {}: clear it with `git update-index --no-assume-unchanged --no-skip-worktree -- <path>`",
            hidden.join(", ")
        )));
    }
    let status = ["status", "--porcelain", "-z", "--untracked-files=all"];
    Ok(!crate::git::bytes(dir, &status)?.is_empty())
}

/// What a Git operation in progress leaves: a path in the Git folder, or a ref (`true`),
/// which a reftable repository keeps in no file. Then how its worker ends it, and the one
/// ordinary ending setup tries once on one an ended claim left. `git am` and `git rebase
/// --apply` share `rebase-apply`, and only `git am` marks it `applying`: that row comes first.
const IN_PROGRESS: &[(&str, bool, &str, &str)] = &[
    (
        "rebase-merge",
        false,
        "git rebase --continue or --abort",
        "rebase --abort",
    ),
    (
        "rebase-apply/applying",
        false,
        "git am --continue or --abort",
        "am --abort",
    ),
    (
        "rebase-apply",
        false,
        "git rebase --continue or --abort",
        "rebase --abort",
    ),
    (
        "MERGE_HEAD",
        false,
        "git merge --continue or --abort",
        "merge --abort",
    ),
    (
        "CHERRY_PICK_HEAD",
        true,
        "git cherry-pick --continue or --abort",
        "cherry-pick --abort",
    ),
    (
        "REVERT_HEAD",
        true,
        "git revert --continue or --abort",
        "revert --abort",
    ),
    (
        "sequencer",
        false,
        "git cherry-pick --quit or git revert --quit",
        "cherry-pick --quit",
    ),
    ("BISECT_LOG", false, "git bisect reset", "bisect reset"),
];

/// Where Git keeps an operation's mark, when it is there. Each mark is asked the way Git
/// keeps it: a path, one a call and read whole, or a revision.
fn marked(dir: &Path, mark: &str, is_ref: bool) -> Result<Option<String>, Error> {
    let (what, there) = match is_ref {
        true => (
            mark.to_owned(),
            holds(dir, &["rev-parse", "--verify", "--quiet", mark])?,
        ),
        false => {
            let path = git(
                dir,
                &["rev-parse", "--path-format=absolute", "--git-path", mark],
            )?;
            let there = Path::new(&path).exists();
            (path, there)
        }
    };
    Ok(there.then_some(what))
}

/// Before a submit commits or pushes anything: no Git operation is in progress in the
/// worktree, whoever started it, since `HEAD` is then not the worker's result; and `HEAD`
/// is where the claim put it, detached for a direct card and on its branch otherwise.
pub fn idle(dir: &Path, branch: Option<&str>) -> Result<(), Error> {
    for (mark, is_ref, ends, _) in IN_PROGRESS {
        if let Some(what) = marked(dir, mark, *is_ref)? {
            return Err(Error::Input(format!(
                "{what} says a Git operation is in progress: end it with {ends}, then submit again"
            )));
        }
    }
    let current = git(dir, &["branch", "--show-current"])?;
    match (branch, current.as_str()) {
        (None, "") => Ok(()),
        (Some(name), current) if current == name => Ok(()),
        (None, branch) => Err(Error::Input(format!(
            "HEAD is on the branch {branch}, and a direct card works detached: `git checkout --detach`, then submit again"
        ))),
        (Some(name), _) => Err(Error::Input(format!(
            "HEAD is not on the card's branch {name}: check it out, then submit again"
        ))),
    }
}

/// Step 3: puts the worktree where the claim's card kind says, and checks it. It runs only
/// for a claim the folder's file does not name, so what the folder holds is an ended claim's.
/// A scratch worktree is reset, whatever is there. Otherwise each Git operation left in
/// progress gets its one ordinary ending, once, and changes not on the card's branch are
/// stashed under a name holding the ended claim's card, so none is carried into this card's
/// commit. Where Git refuses either, or the stash leaves anything Git shows, the error gives
/// the claim back, and the folder waits for a person to clean it.
pub fn check_out(dir: &Path, file: &ClaimFile) -> Result<(), Error> {
    let place = file.place()?;
    let scratch = matches!(place, Place::Detached { scratch: true, .. });
    for (mark, is_ref, _, end) in IN_PROGRESS {
        if !scratch && marked(dir, mark, *is_ref)?.is_some() {
            git(dir, &end.split(' ').collect::<Vec<_>>())?;
        }
    }
    let here = match &place {
        Place::Branch { target, .. } => git(dir, &["branch", "--show-current"])? == target.branch,
        Place::Detached { scratch, .. } => *scratch,
    };
    if (!here || file.merge_start.is_some()) && dirty(dir)? {
        let ended = ClaimFile::read(dir).map_or("no claim cm recorded".to_owned(), |f| {
            format!("card {}", f.card)
        });
        let name = format!("cm: left by {ended}, put aside for claim {}", file.claim);
        git(dir, &["stash", "push", "--include-untracked", "-m", &name])?;
        let left = git(dir, &["status", "--porcelain", "--untracked-files=all"])?;
        if !left.is_empty() {
            return Err(Error::Input(format!(
                "Git still shows {} after the stash `{name}` (a repository inside the folder, or files a stashed ignore rule hid): the folder waits for a person to clean it",
                left.replace('\n', ", ")
            )));
        }
    }
    let (target, accepted) = match place {
        Place::Detached { commit, scratch } => return detach(dir, &commit, scratch),
        Place::Branch { target, accepted } => (target, accepted),
    };
    let name = target.branch.as_str();
    if let Some(accepted) = accepted {
        let start = file.merge_start.as_ref().unwrap_or(&accepted);
        return check_out_merge(dir, name, &accepted, start, &file.tip, here);
    }
    let remote = crate::git::remote_has(dir, name)?;
    if let (Some(pull), false) = (target.pull, remote) {
        return Err(Error::Input(format!(
            "origin has no branch {name} of the pull request #{pull} the card adopts: cm makes no branch for it"
        )));
    }
    let local = holds(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )?;
    if here {
        commit_all(dir, "An earlier attempt was cut short; its changes, kept")?;
    }
    match (here || local, remote) {
        (true, true) => {
            if !here {
                git(dir, &["checkout", "--quiet", name])?;
            }
            let tip = crate::git::remote_tip(dir, name)?;
            git(dir, &["merge", "--quiet", "--ff-only", tip.as_str()])?;
        }
        (true, false) => {
            if !here {
                git(dir, &["checkout", "--quiet", name])?;
            }
        }
        (false, true) => {
            let tip = crate::git::remote_tip(dir, name)?;
            git(dir, &["checkout", "--quiet", "-b", name, tip.as_str()])?;
        }
        (false, false) => {
            let base = fetched(dir, &based(target)?)?;
            git(dir, &["checkout", "--quiet", "-b", name, base.as_str()])?;
        }
    }
    Ok(())
}

/// Advance to the verified remote tip or keep a first resolution an earlier worker committed
/// locally. Further edits must be made from the verified resolution under the current claim.
fn check_out_merge(
    dir: &Path,
    name: &str,
    accepted: &Oid,
    start: &Oid,
    main: &Oid,
    here: bool,
) -> Result<(), Error> {
    let local = format!("refs/heads/{name}");
    if holds(dir, &["show-ref", "--verify", "--quiet", &local])? {
        let head = crate::git::commit(dir, &local)?;
        let behind = crate::git::ancestor(dir, &head, start)?;
        let can_continue =
            behind || (start == accepted && merge_resolution(dir, accepted, start, &head, main)?);
        if !can_continue {
            return Err(Error::Input(format!(
                "the local branch {name} is at {head} and cannot continue the merge from {start}"
            )));
        }
        if !here {
            git(dir, &["checkout", "--quiet", name])?;
        }
        if behind && head != *start {
            git(dir, &["merge", "--quiet", "--ff-only", start.as_str()])?;
        }
    } else {
        git(dir, &["checkout", "--quiet", "-b", name, start.as_str()])?;
    }
    clean_merge(dir, name)
}

/// A repeated claim is already laid out. Check it without resetting the previous worker's
/// work or giving back a claim that worker may still hold.
pub(crate) fn verify_merge_start(
    dir: &Path,
    file: &ClaimFile,
    main: &Oid,
    saved: Option<&Oid>,
) -> Result<(), Error> {
    if let Place::Branch {
        target,
        accepted: Some(accepted),
    } = file.place()?
    {
        let name = &target.branch;
        clean_merge(dir, name)?;
        let head = file.head(dir)?;
        let start = file.merge_start.as_ref().unwrap_or(&accepted);
        let remote = crate::git::remote_tip(dir, name)?;
        if (remote != *start && (remote != head || saved != Some(&remote)))
            || (head != *start && !merge_resolution(dir, &accepted, start, &head, main)?)
        {
            return Err(Error::Input(format!(
                "the repeated merge claim started at {start}, but {name} is at {head} locally and {remote} on origin"
            )));
        }
    }
    Ok(())
}

pub(crate) fn clean_merge(dir: &Path, name: &str) -> Result<(), Error> {
    idle(dir, Some(name))?;
    if dirty(dir)? {
        return Err(Error::Input(format!(
            "a merge claim needs a clean {name} worktree with its resolution committed"
        )));
    }
    Ok(())
}

/// Ordered from the base side so the first commit is the one whose parent must be the base.
fn first_parent_history(dir: &Path, base: &Oid, head: &Oid) -> Result<String, Error> {
    git(
        dir,
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            "--parents",
            &format!("{base}..{head}"),
        ],
    )
}

fn first_parent_of(dir: &Path, base: &Oid, head: &Oid) -> Result<bool, Error> {
    Ok(base == head
        || first_parent_history(dir, base, head)?
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            == Some(base.as_str()))
}

/// The first step beyond the accepted head must merge main into it. Review fixes may
/// build on that merge while keeping it in the branch's first-parent history.
pub(crate) fn merge_history(
    dir: &Path,
    accepted: &Oid,
    head: &Oid,
    main: &Oid,
) -> Result<bool, Error> {
    let history = first_parent_history(dir, accepted, head)?;
    let mut fields = history
        .lines()
        .next()
        .unwrap_or_default()
        .split_whitespace();
    match (fields.nth(1), fields.next(), fields.next()) {
        (Some(first), Some(second), None) if first == accepted.as_str() => {
            let second = Oid::parse(second).map_err(|why| Error::Tool {
                command: "git rev-list".to_owned(),
                why,
            })?;
            crate::git::ancestor(dir, &second, main)
        }
        _ => Ok(false),
    }
}

/// A first resolution must itself merge main. A review fix may add commits after the
/// previously verified resolution as long as it keeps that first-parent history.
pub(crate) fn merge_resolution(
    dir: &Path,
    accepted: &Oid,
    start: &Oid,
    head: &Oid,
    main: &Oid,
) -> Result<bool, Error> {
    Ok(merge_history(dir, accepted, head, main)?
        && first_parent_of(dir, start, head)?
        && (start != accepted || crate::git::commit(dir, &format!("{head}^1"))? == *accepted))
}

/// `commit`, fetched from origin by its id, and read back as that commit.
fn fetched(dir: &Path, commit: &Oid) -> Result<Oid, Error> {
    crate::git::fetch(dir, commit.as_str())?;
    let peeled = crate::git::commit(dir, commit.as_str())?;
    match peeled == *commit {
        true => Ok(peeled),
        false => Err(Error::Input(format!(
            "{commit} is not a commit: Git reads it as {peeled}"
        ))),
    }
}

/// `HEAD` detached at `commit`, which must then be `HEAD`. A scratch worktree is fetched to
/// it and reset: what a killed worker left there goes.
fn detach(dir: &Path, commit: &Oid, scratch: bool) -> Result<(), Error> {
    match scratch {
        true => {
            fetched(dir, commit)?;
            git(
                dir,
                &[
                    "checkout",
                    "--quiet",
                    "--detach",
                    "--force",
                    commit.as_str(),
                ],
            )?;
            git(dir, &["clean", "-fdq"])?;
        }
        false => {
            git(dir, &["checkout", "--quiet", "--detach", commit.as_str()])?;
        }
    }
    let head = crate::git::head(dir)?;
    match head == *commit {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "HEAD is {head}, not the claim's {commit}"
        ))),
    }
}

/// Step 4: `.cm/` after the checkout, ignored through `info/exclude`, holding the
/// packet, the result's schema and the claim, and no result from an earlier run. Every
/// worktree of the clone reads that file, so its line is `/.cm/`, anchored: the `.cm/` an
/// earlier cm wrote hides new files under a repository's own `.cm/` folders, and is replaced,
/// every other line kept, by a rename, so no Git reading the file sees it part written.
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
    let listed = std::fs::read(&exclude).or_else(|e| match e.kind() {
        std::io::ErrorKind::NotFound => Ok(Vec::new()),
        _ => Err(Error::io(&exclude, e)),
    })?;
    let lines = listed.split_inclusive(|b| *b == b'\n');
    if !lines.clone().any(|line| line.trim_ascii() == b"/.cm/") {
        let mut kept = Vec::new();
        for line in lines.filter(|line| line.trim_ascii() != b".cm/") {
            kept.extend_from_slice(line.strip_suffix(b"\n").unwrap_or(line));
            kept.push(b'\n');
        }
        kept.extend_from_slice(b"/.cm/\n");
        if let Some(parent) = exclude.parent() {
            std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let fresh = exclude.with_extension(format!("cm-{}", std::process::id()));
        std::fs::write(&fresh, kept).map_err(|e| Error::io(&fresh, e))?;
        std::fs::rename(&fresh, &exclude).map_err(|e| Error::io(&exclude, e))?;
    }
    if !crate::git::ignored(dir, ".cm")? {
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
    put(SCHEMA, pretty(&crate::harness::schema(file.card_kind))?)?;
    let result = dir.join(RESULT);
    match std::fs::remove_file(&result) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::io(&result, e)),
    }?;
    // Last, since a claim skips the setup when this file names it.
    put(CLAIM, pretty(file)?)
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

/// The one form of the diff a patch id is taken of: plumbing, so no `diff.*` display key,
/// colour or rename detection applies; full blob ids; every submodule pointer; the stored
/// bytes, never a `textconv` or external driver's view of them; the algorithm pinned.
const PATCH_DIFF: &[&str] = &[
    "-c",
    "core.quotePath=false",
    "diff-tree",
    "-p",
    "-U0",
    "--no-color",
    "--full-index",
    "--ignore-submodules=none",
    "--diff-algorithm=myers",
    "--indent-heuristic",
    "--no-textconv",
    "--no-ext-diff",
];

/// A change's patch id: the pinned diff from `base`, its merge base, to `head`, through
/// `git patch-id --verbatim`, since white space is part of the change.
pub fn patch_id(dir: &Path, base: &Oid, head: &Oid, merge: bool) -> Result<Oid, Error> {
    let failed = |command: &str, why: String| Error::Tool {
        command: command.to_owned(),
        why,
    };
    let mut args = PATCH_DIFF.to_vec();
    args.extend([base.as_str(), head.as_str()]);
    let diff = crate::git::bytes(dir, &args)?;
    if diff.is_empty() {
        // When a resolution takes the base's version for every conflict, Git emits no
        // patch id. Use the SHA-1 of an empty input to keep the API's 40-hex format.
        if merge {
            return Oid::parse("da39a3ee5e6b4b0d3255bfef95601890afd80709").map_err(Error::Input);
        }
        return Err(Error::Input(format!("no change between {base} and {head}")));
    }
    let out = crate::git::command(dir)?
        .args(["patch-id", "--verbatim"])
        .start(
            "git patch-id --verbatim",
            Mode::Run {
                class: Class::Local,
                shorter: None,
                stdin: Some(&diff),
            },
        )?;
    if !out.status.success() {
        return Err(failed("git patch-id --verbatim", crate::git::stderr(&out)));
    }
    let printed = String::from_utf8_lossy(&out.stdout);
    let id = printed.split_whitespace().next().unwrap_or_default();
    Oid::parse(id).map_err(|_| {
        failed(
            "git patch-id --verbatim",
            format!("no patch id for a diff of {} bytes", diff.len()),
        )
    })
}

/// `gh` run in `dir` as [`gh`] runs it, with the name a failure gives it and its whole output,
/// for a caller that reads the exit code.
pub fn gh_output(dir: &Path, class: Class, args: &[&str]) -> Result<(String, Output), Error> {
    let mut command = format!(
        "gh {}",
        args.iter().take(2).copied().collect::<Vec<_>>().join(" ")
    );
    if let Some(at) = args.iter().position(|a| *a == "-R") {
        command = format!(
            "{command} -R {}",
            args.get(at + 1).copied().unwrap_or_default()
        );
    }
    let out = Spec::new("gh")
        .current_dir(dir)
        .env_remove("GH_REPO")
        .env_remove("GH_FORCE_TTY")
        .env_remove("CLICOLOR_FORCE")
        .args(args)
        .start(&command, Mode::run(class))?;
    Ok((command, out))
}

/// `gh` run in the worktree, with none of the variables that pick another repository or
/// decorate what it prints. Each call names its repository, by `-R` or a pull request's
/// address. A failure names the subcommand and that repository, never every argument.
pub fn gh(dir: &Path, class: Class, args: &[&str]) -> Result<String, Error> {
    let (command, out) = gh_output(dir, class, args)?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned()),
        false => Err(Error::Tool {
            command,
            why: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        }),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Pull {
    url: String,
    head_ref_oid: String,
    is_cross_repository: bool,
    state: String,
}

const PULL_FIELDS: &str = "url,headRefOid,isCrossRepository,state";

fn pulls<T: serde::de::DeserializeOwned + Serialize>(text: &str, args: &str) -> Result<T, Error> {
    crate::strict::subset(text.as_bytes()).map_err(|e| Error::Tool {
        command: format!("gh {args}"),
        why: format!("its answer does not read: {e}"),
    })
}

/// `url` without the credentials an `http`, `https` or `file` URL may carry before its host
/// (`user:token@`); an `ssh` URL keeps its login name and loses any password. Any other
/// form is as Git gave it: an scp-like address carries a login name and no secret.
pub fn uncredentialed(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let Some((user, host)) = authority.rsplit_once('@') else {
        return url.to_owned();
    };
    let kept = match scheme.to_ascii_lowercase().contains("ssh") {
        true => format!("{}@", user.split(':').next().unwrap_or_default()),
        false => String::new(),
    };
    format!("{scheme}://{kept}{host}{path}")
}

/// Where `origin` pushes: its one push URL as Git prints it, `insteadOf` applied, and that
/// URL without credentials, the only form cm prints or hands to another program. Asked
/// before anything is pushed; two push URLs name no one repository.
fn destination(dir: &Path) -> Result<(String, String), Error> {
    let urls = git(dir, &["remote", "get-url", "--push", "--all", "origin"])?;
    match urls.lines().collect::<Vec<_>>()[..] {
        [url] => Ok((url.to_owned(), uncredentialed(url))),
        ref urls => Err(Error::Input(format!(
            "origin has {} push URLs ({}): cm pushes to one repository",
            urls.len(),
            urls.iter()
                .map(|u| uncredentialed(u))
                .collect::<Vec<_>>()
                .join(", ")
        ))),
    }
}

/// Origin's one push URL, read once: `url` as Git gave it, which cm hands only to Git and
/// only in its environment, and `shown`, the same URL without credentials.
pub struct Destination {
    url: String,
    pub shown: String,
}

/// The repository a card branch is pushed to and every forge call names.
pub fn forge_repo(dir: &Path) -> Result<Destination, Error> {
    destination(dir).map(|(url, shown)| Destination { url, shown })
}

/// Pushes `refspec` to `to` and nowhere else, however origin's push URLs have changed since
/// `to` was read.
pub fn push_to(dir: &Path, to: &Destination, refspec: &str) -> Result<(), Error> {
    crate::git::push_to(dir, &to.url, &to.shown, refspec)
}

/// A direct card's push goes where cm reads main back from: origin's one push URL is its
/// fetch URL.
pub fn direct_destination(dir: &Path) -> Result<(), Error> {
    let (push, shown) = destination(dir)?;
    require_fetch_url(dir, &push, &shown, "a direct card's commit")
}

fn require_fetch_url(dir: &Path, push: &str, shown: &str, what: &str) -> Result<(), Error> {
    let fetch = git(dir, &["remote", "get-url", "origin"])?;
    match push == fetch {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "origin pushes to {shown} and fetches from {}: {what} is read back from where it was pushed, so give origin one URL",
            uncredentialed(&fetch)
        ))),
    }
}

impl Destination {
    pub(crate) fn confirm_merge_on_origin(&self, dir: &Path) -> Result<(), Error> {
        require_fetch_url(dir, &self.url, &self.shown, "a merge submission")
    }
}

/// Before the card's branch is pushed: the open pull request of the branch `name` in
/// `repo` that the list proposes, the one at `head` if any. With none open, a closed one
/// that was not merged is a person's close, which stands: the submit stops there and opens
/// no other. The list failing stops the submit while nothing is published.
pub fn proposed(dir: &Path, repo: &str, name: &str, head: &Oid) -> Result<Option<String>, Error> {
    let list = [
        "pr",
        "list",
        "-R",
        repo,
        "--head",
        name,
        "--state",
        "all",
        "--limit",
        "1000",
        "--json",
        PULL_FIELDS,
    ];
    let listed: Vec<Pull> = pulls(&gh(dir, Class::Local, &list)?, "pr list")?;
    let here: Vec<&Pull> = listed.iter().filter(|p| !p.is_cross_repository).collect();
    let open: Vec<&Pull> = here.iter().copied().filter(|p| p.state == "OPEN").collect();
    let chosen = open
        .iter()
        .find(|p| p.head_ref_oid == head.as_str())
        .or(open.first());
    match (chosen, here.iter().find(|p| p.state == "CLOSED")) {
        (Some(pull), _) => Ok(Some(pull.url.clone())),
        (None, Some(closed)) => Err(Error::Input(format!(
            "the pull request {} of {name} was closed without a merge, and a close stands: cm opens no other for the card, so ask with `cm ask`",
            closed.url
        ))),
        (None, None) => Ok(None),
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Named {
    #[serde(flatten)]
    pull: Pull,
    head_ref_name: String,
}

/// Before the card's branch is pushed: the pull request the card adopts, read by its number,
/// which must be open, from `repo` and from the branch `name`. cm opens no other for the card,
/// so anything else stops the submit while nothing is published.
pub fn adopted(dir: &Path, repo: &str, number: u64, name: &str) -> Result<String, Error> {
    let number = number.to_string();
    let fields = format!("{PULL_FIELDS},headRefName");
    let view: Named = pulls(
        &gh(
            dir,
            Class::Local,
            &["pr", "view", &number, "-R", repo, "--json", &fields],
        )?,
        "pr view",
    )?;
    match (
        view.pull.state.as_str(),
        view.pull.is_cross_repository,
        view.head_ref_name == name,
    ) {
        ("OPEN", false, true) => Ok(view.pull.url),
        (state, cross, _) => Err(Error::Input(format!(
            "the pull request #{number} the card adopts is {state} from {} (from another repository: {cross}), not open from {name} in {repo}: cm opens no other for the card, so ask with `cm ask`",
            view.head_ref_name
        ))),
    }
}

/// The kept revision has a specific pull request. Even if another pull request for this
/// branch is open now, a person's close of that request still stands before a retry pushes.
pub(crate) fn require_open_merge_pull(
    dir: &Path,
    repo: &str,
    name: &str,
    url: &str,
) -> Result<(), Error> {
    let fields = format!("{PULL_FIELDS},headRefName");
    let view: Named = pulls(
        &gh(dir, Class::Local, &["pr", "view", url, "--json", &fields])?,
        "pr view",
    )?;
    if view.pull.url == url
        && view.pull.state == "OPEN"
        && !view.pull.is_cross_repository
        && view.head_ref_name == name
    {
        return Ok(());
    }
    Err(Error::Input(format!(
        "the pull request {url} must still be open from {repo}:{name}. The forge returned {} ({}) from {} (from another repository: {})",
        view.pull.url, view.pull.state, view.head_ref_name, view.pull.is_cross_repository
    )))
}

/// After the push: the pull request the list proposed, or one opened now, accepted from one
/// read of it alone, which must say it is open, from `repo` and at `head`, the commit cm
/// pushed. The forge may take a moment to move a pull request's head after a push, so that
/// read is made again for a few seconds before cm says the head is another.
pub fn opened(
    dir: &Path,
    repo: &str,
    name: &str,
    head: &Oid,
    proposed: Option<String>,
    title: &str,
    body: &str,
) -> Result<String, Error> {
    let url = match proposed {
        Some(url) => url,
        None => {
            let made = gh(
                dir,
                Class::Network,
                &[
                    "pr", "create", "-R", repo, "--head", name, "--title", title, "--body", body,
                ],
            )?;
            made.lines().last().unwrap_or_default().to_owned()
        }
    };
    confirmed_pull(dir, repo, name, head, &url)
}

pub(crate) fn confirmed_pull(
    dir: &Path,
    repo: &str,
    name: &str,
    head: &Oid,
    url: &str,
) -> Result<String, Error> {
    let mut seen = String::new();
    for _ in 0..10 {
        let view: Pull = pulls(
            &gh(
                dir,
                Class::Local,
                &["pr", "view", url, "--json", PULL_FIELDS],
            )?,
            "pr view",
        )?;
        let at = view.head_ref_oid == head.as_str();
        match (view.state.as_str(), view.is_cross_repository, at) {
            ("OPEN", false, true) => return Ok(view.url),
            ("OPEN", false, false) => seen = format!("at {}", view.head_ref_oid),
            ("OPEN", true, _) => {
                return Err(Error::Input(format!(
                    "the pull request {url} for {name} is from another repository than {repo}"
                )));
            }
            ("MERGED", _, _) => {
                return Err(Error::Input(format!(
                    "the pull request {url} for {name} is merged: if the work is already merged, submit with --commit"
                )));
            }
            (state, _, _) => {
                return Err(Error::Input(format!(
                    "the pull request {url} for {name} is {state}, not open"
                )));
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err(Error::Input(format!(
        "the pull request {url} for {name} is {seen}, not at the pushed {head}"
    )))
}

/// What cm can know about one process's working directory. There is no third answer:
/// anything else is unknown, and unknown skips the delete.
#[derive(Debug, PartialEq, Eq)]
enum Cwd {
    /// The directory's device and inode as the kernel gives them, and the canonical path
    /// of the one the process table names, when that path is this live directory.
    At {
        id: (u64, u64),
        path: Option<PathBuf>,
    },
    /// Proof that the process no longer exists.
    Gone,
}

/// A directory's device and inode.
type Inode = (u64, u64);

/// A directory by what it is, not by what it is called: its device and inode.
fn identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .ok()
        .filter(std::fs::Metadata::is_dir)
        .map(|m| (m.dev(), m.ino()))
}

/// The canonical path of `path`, when it names the live directory `id`.
fn named(path: &Path, id: (u64, u64)) -> Option<PathBuf> {
    let real = std::fs::canonicalize(path).ok()?;
    (identity(&real) == Some(id)).then_some(real)
}

/// The tree at `dir`: its top's device and inode, and every directory in it by the same,
/// found by one walk from its canonical path that follows no link below it. Each entry is
/// read once, without following it. A directory gone during the walk is left out; any
/// other failure to read one is an error.
fn directories(dir: &Path) -> Result<(Inode, HashSet<Inode>), String> {
    use std::os::unix::fs::MetadataExt;
    let start = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let root = identity(&start).ok_or(format!("{} is not a directory", dir.display()))?;
    let mut found = HashSet::from([root]);
    let mut todo = vec![start];
    while let Some(next) = todo.pop() {
        let listed = match std::fs::read_dir(&next) {
            Ok(listed) => listed,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} cannot be listed: {e}", next.display())),
        };
        for entry in listed {
            let entry = entry.map_err(|e| format!("{} cannot be listed: {e}", next.display()))?;
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("{} cannot be read: {e}", entry.path().display())),
            };
            if meta.is_dir() {
                found.insert((meta.dev(), meta.ino()));
                todo.push(entry.path());
            }
        }
    }
    Ok((root, found))
}

/// Whether an ancestor of `path`, a canonical path, is the directory `top`: the second proof
/// of inside, for a directory the walk missed because it moved while the walk ran. An
/// ancestor that cannot be read is no answer.
fn below(path: &Path, top: (u64, u64)) -> Result<bool, String> {
    for ancestor in path.ancestors() {
        match identity(ancestor) {
            Some(id) if id == top => return Ok(true),
            Some(_) => {}
            None => return Err(format!("{} cannot be read", ancestor.display())),
        }
    }
    Ok(false)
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
    match (std::fs::read_link(&link), identity(&link)) {
        (Ok(text), Some(id)) => Ok(Cwd::At {
            id,
            path: named(&text, id),
        }),
        (Ok(_), None) => Err(unreadable(name, pid)),
        (Err(_), _) => match std::fs::symlink_metadata(&proc) {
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
    let out = Spec::new("lsof")
        .args(["-a", "-p", pid, "-d", "cwd", "-FDin"])
        .start(
            &format!("lsof -a -p {pid} -d cwd -FDin"),
            Mode::run(Class::Probe),
        )
        .map_err(|e| e.probe_reason("lsof"))?;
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
            if let Some(id) = device.zip(inode) {
                let path = text(path).and_then(|p| named(Path::new(&p), id));
                return Ok(Cwd::At { id, path });
            }
        }
    }
    let alive = Spec::new("ps")
        .args(["-p", pid, "-o", "pid="])
        .start(&format!("ps -p {pid} -o pid="), Mode::run(Class::Probe))
        .map_err(|e| e.probe_reason("ps"))?;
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
    let out = Spec::new("pgrep")
        .args(args.iter().copied())
        .start(
            &format!("pgrep {}", args.join(" ")),
            Mode::run(Class::Probe),
        )
        .map_err(|e| e.probe_reason("pgrep"))?;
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

/// Every running `cargo` and `rustc` whose working directory is inside `dir`: by device
/// and inode, it is one of the tree's directories, whatever it is called and wherever it
/// is mounted. Outside must be proven twice: a path names that live directory, and no
/// ancestor of that path is the tree's top. Err: could not tell.
fn builds_inside(dir: &Path) -> Result<Vec<String>, String> {
    let (top, tree) = directories(dir)?;
    let mut inside = Vec::new();
    for name in ["cargo", "rustc"] {
        for pid in listed(name)? {
            match cwd_of(name, &pid)? {
                Cwd::At { id, .. } if tree.contains(&id) => inside.push(pid),
                Cwd::At {
                    path: Some(path), ..
                } => {
                    if below(&path, top)? {
                        inside.push(pid);
                    }
                }
                Cwd::Gone => {}
                Cwd::At { path: None, .. } => return Err(unreadable(name, &pid)),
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

#[cfg(test)]
mod tests {
    use super::{
        ClaimFile, below, commit_all, directories, identity, idle, patch_id, reap, reapable,
        uncredentialed,
    };
    use crate::git::{Oid, git};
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

    fn id(work: &std::path::Path, at: &str) -> Oid {
        Oid::parse(&git(work, &["rev-parse", at]).unwrap()).unwrap()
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
        let base = id(&work, "HEAD");
        sh(&work, &["checkout", "-q", "-b", "card"]);
        std::fs::write(work.join("a.txt"), "1\n2\n3\n4\n5\n6\nseven\n8\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "card"]);
        let first = patch_id(&work, &base, &id(&work, "HEAD"), false).unwrap();
        sh(&work, &["checkout", "-q", "main"]);
        std::fs::write(work.join("a.txt"), "1\n2\n3\n4\nfive\n6\n7\n8\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "beside"]);
        sh(&work, &["checkout", "-q", "card"]);
        sh(&work, &["merge", "-q", "--no-edit", "main"]);
        let merged_base = id(&work, "main");
        assert_eq!(
            patch_id(&work, &merged_base, &id(&work, "HEAD"), false).unwrap(),
            first
        );
        sh(&work, &["checkout", "-q", "-b", "spaced", base.as_str()]);
        std::fs::write(work.join("a.txt"), "1\n2\n3\n4\n5\n6\nse ven\n8\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "spaced"]);
        assert_ne!(
            patch_id(&work, &base, &id(&work, "HEAD"), false).unwrap(),
            first
        );
    }

    #[test]
    fn a_trailing_space_on_the_last_added_line_is_a_new_patch_id() {
        let (_dir, work) = repository();
        let base = id(&work, "HEAD");
        let mut ids = Vec::new();
        for (branch, last) in [("plain", "eight\n"), ("spaced", "eight \n")] {
            sh(&work, &["checkout", "-q", "-b", branch, base.as_str()]);
            std::fs::write(work.join("a.txt"), format!("1\n2\n3\n4\n5\n6\n7\n{last}")).unwrap();
            sh(&work, &["commit", "-q", "-am", branch]);
            ids.push(patch_id(&work, &base, &id(&work, "HEAD"), false).unwrap());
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
        let base = id(&work, "HEAD");
        std::fs::write(work.join(".git/info/attributes"), "*.txt diff=one\n").unwrap();
        sh(
            &work,
            &["config", "diff.one.textconv", "sed s/[0-9a-z]*/x/"],
        );
        let mut ids = Vec::new();
        for (branch, line) in [("a", "seven"), ("b", "eleven")] {
            sh(&work, &["checkout", "-q", "-b", branch, base.as_str()]);
            std::fs::write(work.join("a.txt"), format!("1\n2\n3\n4\n5\n6\n{line}\n8\n")).unwrap();
            sh(&work, &["commit", "-q", "-am", branch]);
            ids.push(patch_id(&work, &base, &id(&work, "HEAD"), false).unwrap());
        }
        assert_ne!(ids[0], ids[1]);
    }

    fn claim_file(work: &std::path::Path, reap: &[&str]) -> ClaimFile {
        let file = ClaimFile {
            epoch: "demo".parse().unwrap(),
            lane: "review".parse().unwrap(),
            launch: "launch-1".parse().unwrap(),
            reap: reap.iter().map(|p| (*p).to_owned()).collect(),
            tip: id(work, "HEAD"),
            direct: false,
            card: "card-1".to_owned(),
            claim: "claim-1".to_owned(),
            card_kind: crate::api::types::CardKind::Bug,
            generation: 1,
            lease_until: Some(100),
            target: None,
            judges: None,
            pins: Vec::new(),
            preflight_at_tip: false,
            merge_start: None,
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

    /// Two changes, the same but for one file's bytes, under a branch per change.
    fn two_ids(work: &std::path::Path, change: &dyn Fn(&std::path::Path, &str)) -> (Oid, Oid) {
        let base = id(work, "HEAD");
        let mut ids = Vec::new();
        for which in ["a", "b"] {
            sh(work, &["checkout", "-q", "-b", which, base.as_str()]);
            change(work, which);
            sh(work, &["commit", "-q", "-m", which]);
            ids.push(patch_id(work, &base, &id(work, "HEAD"), false).unwrap());
        }
        (ids.remove(0), ids.remove(0))
    }

    /// Cell Cf2: a submodule pointer is part of the change, whatever `.gitmodules` says.
    #[test]
    fn two_submodule_pointers_are_two_patch_ids() {
        let (_dir, work) = repository();
        std::fs::write(
            work.join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n\tignore = all\n",
        )
        .unwrap();
        sh(&work, &["add", ".gitmodules"]);
        sh(&work, &["commit", "-q", "-m", "modules"]);
        let (a, b) = two_ids(&work, &|work, which| {
            let pointer = match which {
                "a" => "1111111111111111111111111111111111111111",
                _ => "2222222222222222222222222222222222222222",
            };
            std::fs::write(work.join("a.txt"), "1\n2\n3\n4\n5\n6\nseven\n8\n").unwrap();
            sh(work, &["add", "a.txt"]);
            let entry = format!("160000,{pointer},sub");
            sh(work, &["update-index", "--add", "--cacheinfo", &entry]);
        });
        assert_ne!(a, b);
    }

    /// Cell Cf3: the user's and the repository's display settings do not move the id.
    #[test]
    fn display_settings_do_not_move_the_patch_id() {
        let change = |work: &std::path::Path, _: &str| {
            std::fs::write(work.join("a.txt"), "1\n2\n3\n4\n5\n6\nseven\n8\n").unwrap();
            std::fs::write(work.join("caf\u{e9}.txt"), "new\n").unwrap();
            std::fs::write(work.join("blob.bin"), b"\x00\x01\x02").unwrap();
            sh(work, &["add", "--all"]);
        };
        let (_plain_dir, plain) = repository();
        let (want, _) = two_ids(&plain, &change);
        let (_dir, work) = repository();
        for (key, value) in [
            ("diff.noprefix", "true"),
            ("diff.srcPrefix", "x/"),
            ("diff.renames", "false"),
            ("diff.renameLimit", "1"),
            ("diff.interHunkContext", "9"),
            ("core.quotePath", "true"),
            ("core.abbrev", "12"),
            ("color.ui", "always"),
            ("diff.algorithm", "patience"),
            ("diff.indentHeuristic", "false"),
        ] {
            sh(&work, &["config", key, value]);
        }
        let (got, _) = two_ids(&work, &change);
        assert_eq!(got, want);
    }

    /// Cell Wi4: conflict markers are never committed as the card's work.
    #[test]
    fn an_unresolved_conflict_is_refused_not_committed() {
        let (_dir, work) = repository();
        sh(&work, &["checkout", "-q", "-b", "side"]);
        std::fs::write(work.join("a.txt"), "side\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "side"]);
        sh(&work, &["checkout", "-q", "main"]);
        std::fs::write(work.join("a.txt"), "main\n").unwrap();
        sh(&work, &["commit", "-q", "-am", "main"]);
        let merged = Command::new("git")
            .current_dir(&work)
            .args(["merge", "-q", "side"])
            .output()
            .unwrap();
        assert!(!merged.status.success(), "the fixture must conflict");
        let refused = commit_all(&work, "work").unwrap_err().to_string();
        assert!(refused.contains("conflict"), "{refused}");
    }

    /// Cell By1: a tracked name that is not UTF-8 is looked up by its bytes.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_hidden_edit_to_a_name_that_is_not_utf8_is_refused() {
        use std::os::unix::ffi::OsStrExt;
        let (_dir, work) = repository();
        let name = std::ffi::OsStr::from_bytes(b"caf\xff.txt");
        std::fs::write(work.join(name), "one\n").unwrap();
        sh(&work, &["add", "--all"]);
        sh(&work, &["commit", "-q", "-m", "bytes"]);
        let listed = Command::new("git")
            .current_dir(&work)
            .args(["ls-files", "-z"])
            .output()
            .unwrap();
        let path = listed
            .stdout
            .split(|b| *b == 0)
            .find(|p| p.starts_with(b"caf"))
            .unwrap()
            .to_vec();
        let status = Command::new("git")
            .current_dir(&work)
            .args(["update-index", "--assume-unchanged", "--"])
            .arg(std::ffi::OsStr::from_bytes(&path))
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::write(work.join(name), "edited\n").unwrap();
        assert!(commit_all(&work, "work").is_err());
    }

    /// Cells Pr1 and Pr6: inside is by device and inode, whatever names the directory, and
    /// a tree that cannot be read whole is no answer.
    #[test]
    fn a_directory_is_inside_by_what_it_is_not_by_its_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        let deep = tree.join("target/debug/deps");
        let sibling = dir.path().join("sibling");
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::create_dir_all(&sibling).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(tree.join("target/debug"), &alias).unwrap();
        std::os::unix::fs::symlink(&sibling, tree.join("out")).unwrap();
        let (_, inside) = directories(&tree).unwrap();
        assert!(inside.contains(&identity(&alias).unwrap()), "another name");
        assert!(inside.contains(&identity(&deep).unwrap()), "a nested one");
        assert!(
            !inside.contains(&identity(&sibling).unwrap()),
            "a sibling, by a link"
        );
        let locked = tree.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unread = directories(&tree);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unread.is_err());
    }

    /// Case table 6, Id5: a tree named by a path so long that its entries' paths pass the
    /// system's limit is walked whole, from its canonical path.
    #[test]
    fn a_tree_named_by_a_long_path_is_walked_whole() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        let child = tree.join("c".repeat(40));
        std::fs::create_dir_all(&child).unwrap();
        let limit = match cfg!(target_os = "linux") {
            true => 4096,
            false => 1024,
        };
        let mut padded = tree.clone().into_os_string();
        while padded.len() < limit - 20 {
            padded.push("/.");
        }
        let (_, found) = directories(std::path::Path::new(&padded)).unwrap();
        assert!(
            found.contains(&identity(&child).unwrap()),
            "a folder left out"
        );
    }

    /// Id3: a folder that can be listed and not searched leaves its entries unread, which
    /// is no answer, not a smaller tree.
    #[test]
    fn a_folder_that_cannot_be_searched_is_no_answer() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shut = dir.path().join("tree/shut");
        std::fs::create_dir_all(shut.join("inner")).unwrap();
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o444)).unwrap();
        let walked = directories(&dir.path().join("tree"));
        std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(walked.is_err(), "{walked:?}");
    }

    /// Id8: a directory the walk did not see, under the top, is inside by its ancestors; one
    /// beside the tree is not.
    #[test]
    fn a_directory_the_walk_missed_is_inside_by_its_ancestors() {
        let dir = tempfile::tempdir().unwrap();
        let tree = dir.path().join("tree");
        std::fs::create_dir_all(&tree).unwrap();
        let (top, found) = directories(&tree).unwrap();
        let later = tree.join("later/deep");
        let beside = dir.path().join("beside");
        std::fs::create_dir_all(&later).unwrap();
        std::fs::create_dir_all(&beside).unwrap();
        let later = std::fs::canonicalize(&later).unwrap();
        assert!(!found.contains(&identity(&later).unwrap()));
        assert!(below(&later, top).unwrap());
        assert!(!below(&std::fs::canonicalize(&beside).unwrap(), top).unwrap());
    }

    /// Case table 7, K4: credentials are cut from what cm prints or gives `gh`.
    #[test]
    fn a_url_loses_its_credentials_and_nothing_else() {
        for (url, want) in [
            ("https://host/o/r.git", "https://host/o/r.git"),
            ("https://user:token@host/o/r.git", "https://host/o/r.git"),
            ("https://token@host/o/r.git", "https://host/o/r.git"),
            ("https://u:t@k@host/o/r.git", "https://host/o/r.git"),
            ("git@host:o/r.git", "git@host:o/r.git"),
            ("ssh://git@host:2222/o/r.git", "ssh://git@host:2222/o/r.git"),
            ("ssh://git:secret@host/o/r.git", "ssh://git@host/o/r.git"),
            ("https://host/o/r@v2.git", "https://host/o/r@v2.git"),
            ("file://u:t@localhost/x/o.git", "file://localhost/x/o.git"),
            ("/x/o.git", "/x/o.git"),
        ] {
            assert_eq!(uncredentialed(url), want, "{url}");
        }
    }

    /// Op7, Op12, Op13 (K7): every operation is seen in a Git folder whose path holds a
    /// newline, and a stopped cherry-pick or revert on a reftable repository.
    #[test]
    fn every_operation_in_progress_is_seen_whatever_the_path_or_ref_backend() {
        let starts: [(&str, &[&[&str]]); 5] = [
            ("a merge", &[&["merge", "-q", "side"]]),
            ("a cherry-pick", &[&["cherry-pick", "side"]]),
            ("a revert", &[&["revert", "--no-edit", "HEAD~1"]]),
            ("a bisect", &[&["bisect", "start"]]),
            ("a rebase paused", &[&["rebase", "-q", "side"]]),
        ];
        for (format, lined) in [("files", true), ("reftable", false)] {
            for (what, commands) in starts {
                let dir = tempfile::tempdir().unwrap();
                let work = match lined {
                    true => dir.path().join("a\nb"),
                    false => dir.path().join("work"),
                };
                std::fs::create_dir_all(&work).unwrap();
                let init = format!("--ref-format={format}");
                sh(&work, &["init", "-q", &init, "-b", "main"]);
                sh(&work, &["config", "user.email", "t@example.invalid"]);
                sh(&work, &["config", "user.name", "t"]);
                std::fs::write(work.join("a.txt"), "1\n").unwrap();
                sh(&work, &["add", "."]);
                sh(&work, &["commit", "-q", "-m", "base"]);
                sh(&work, &["checkout", "-q", "-b", "side"]);
                std::fs::write(work.join("a.txt"), "side\n").unwrap();
                sh(&work, &["commit", "-q", "-am", "side"]);
                sh(&work, &["checkout", "-q", "main"]);
                std::fs::write(work.join("a.txt"), "main\n").unwrap();
                sh(&work, &["commit", "-q", "-am", "main"]);
                if what == "a revert" {
                    std::fs::write(work.join("a.txt"), "after\n").unwrap();
                    sh(&work, &["commit", "-q", "-am", "after"]);
                    std::fs::write(work.join("a.txt"), "later\n").unwrap();
                    sh(&work, &["commit", "-q", "-am", "later"]);
                }
                sh(&work, &["checkout", "-q", "--detach"]);
                for command in commands {
                    let _ = Command::new("git")
                        .current_dir(&work)
                        .args(*command)
                        .output();
                }
                if what != "a bisect" {
                    std::fs::write(work.join("a.txt"), "resolved\n").unwrap();
                    sh(&work, &["add", "a.txt"]);
                }
                let said = idle(&work, None).unwrap_err().to_string();
                assert!(said.contains("in progress"), "{format} {what}: {said}");
            }
        }
    }
}
