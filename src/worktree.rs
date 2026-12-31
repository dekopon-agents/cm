//! A worker's worktree: what `cm claim --worktree` lays out before the work, and what
//! `cm submit`, `cm verdict`, `cm bug-result`, `cm ask` and `cm release` do with it
//! when they report, so a worker never computes a patch id or checks a commit by hand.
//!
//! One folder holds one lane's newest claim, in `.cm/claim.json`. A report given a
//! `--launch` that file was not written for does nothing.

mod retry;

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api::types::{CardKind, Pin, RevisionBody, Target, TargetBase};
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::git::{Oid, git, holds};
use crate::id::{Id, same};
use crate::spawn::{Class, Mode, Spec};

pub const CLAIM: &str = ".cm/claim.json";
pub const UNSENT: &str = ".cm/unsent.json";
pub const PACKET: &str = ".cm/packet.md";
pub(crate) const SCHEMA: &str = ".cm/result.schema.json";
pub const RESULT: &str = ".cm/result.json";
pub(crate) const MERGE: &str = "merge";

/// The claim a worktree holds: what cm itself knows (the epoch, lane and launch,
/// main's tip when it claimed, and the caller's word that the repository takes no
/// pull requests), and the reply's own fields in the document's types. Where the worktree
/// is put, and what a report may send, is read from these alone.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClaimFile {
    pub epoch: Id,
    pub lane: Id,
    pub launch: Id,
    // Round-trip old claims through the strict decoder. Only the loop cleans clones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reap: Vec<String>,
    /// The floor a named work commit must be beyond. For manual direct work this is main
    /// as fetched before the harness starts, regardless of the checkout pin. Otherwise it
    /// is the tip fetched for the claim, or the original client base on a repeated claim.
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
}

/// Where a claim puts the worktree.
pub enum Place<'a> {
    /// A work card in a repository that takes pull requests: on the target's branch.
    Branch(&'a Target),
    /// A merge claim starts from origin's branch, based on the accepted head.
    Merge(&'a Target, Oid),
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

    /// Where the card's kind puts the worktree: a work card on its target's branch, or at
    /// main's tip with `--direct`; a preflight at the target's base or at main's tip when
    /// claimed before cloning without a base; a review or ship card at
    /// the head it judges; a bug card at main's tip.
    pub fn place(&self) -> Result<Place<'_>, Error> {
        let lacks = |what: &str| Error::BadReply {
            operation: "claim",
            why: format!("a {} card's claim names no {what}", self.card_kind),
        };
        let target = || self.target.as_ref().ok_or_else(|| lacks("target"));
        match (self.card_kind, self.direct) {
            (CardKind::Work, false) if same(self.lane.as_str(), MERGE) => {
                let target = target()?;
                let Some(TargetBase::AcceptedBase(base)) = &target.base else {
                    return Err(lacks("accepted head"));
                };
                Ok(Place::Merge(
                    target,
                    replied(&base.commit, "accepted head")?,
                ))
            }
            (CardKind::Work, false) => Ok(Place::Branch(target()?)),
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
            // The claim's intake refuses a check card before this is reached.
            (CardKind::Check, _) => Err(no_check_worker()),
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

/// A check gate is judged by the ship script, which makes its own claims: every other claim of
/// a check card is refused as soon as the reply names one.
pub(crate) fn no_check_worker() -> Error {
    Error::Input(
        "no agent or person judges a check card: the ship script does, on the lane ship, in \
         `cm run --loop` or `cm run --once --worktree <checkout>`"
            .to_owned(),
    )
}

/// The commit the target's work starts from, whether a preflight read it or a client gave it.
pub(crate) fn based(target: &Target) -> Result<Oid, Error> {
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
pub(crate) fn replied(text: &str, what: &str) -> Result<Oid, Error> {
    Oid::parse(text).map_err(|why| Error::BadReply {
        operation: "claim",
        why: format!("the {what}: {why}"),
    })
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

/// Check the checkout before claiming and report whether it still needs populating.
pub fn ready(dir: &Path) -> Result<bool, Error> {
    crate::git::top(dir)?;
    waiting(dir)?;
    pending_checkout(dir)
}

pub(crate) enum Checkout {
    Default,
    Existing(PathBuf),
    Missing(PathBuf),
}

impl Checkout {
    pub(crate) fn find(dir: Option<PathBuf>) -> Result<Self, Error> {
        let Some(dir) = dir else {
            return Ok(Self::Default);
        };
        match std::fs::symlink_metadata(&dir) {
            Ok(_) => Ok(Self::Existing(dir)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::Missing(dir)),
            Err(error) => Err(Error::io(&dir, error)),
        }
    }

    pub(crate) fn needs_origin(&self) -> Result<bool, Error> {
        match self {
            Self::Missing(_) | Self::Default => Ok(true),
            // A lost reply can leave a clone awaiting its target.
            Self::Existing(dir) => pending_checkout(dir),
        }
    }
}

const PENDING_CHECKOUT: &str = "cm.pendingCheckout";

/// A pending clone may still be discarded by its creator. Lock the directory
/// itself so a crash releases it without leaving a lock file for the retry.
pub(crate) fn lock_pending(dir: &Path) -> Result<FileLock, Error> {
    let io = |error| Error::io(dir, error);
    let file = std::fs::File::open(dir).map_err(io)?;
    match FileLock::try_lock(file) {
        Ok(lock) => {
            // Cleanup may have moved the directory between open and lock.
            check_locked(dir, &lock, dir.metadata().map_err(io)?)?;
            Ok(lock)
        }
        Err(std::fs::TryLockError::WouldBlock) => Err(Error::Input(format!(
            "{} is in use by another agent. Retry when it finishes",
            dir.display()
        ))),
        Err(std::fs::TryLockError::Error(error)) => Err(io(error)),
    }
}

pub(crate) fn check_locked(
    dir: &Path,
    lock: &FileLock,
    current: std::fs::Metadata,
) -> Result<(), Error> {
    use std::os::unix::fs::MetadataExt;
    let held = lock
        .file()
        .metadata()
        .map_err(|error| Error::io(dir, error))?;
    if (current.dev(), current.ino()) != (held.dev(), held.ino()) {
        return Err(Error::Input(format!("{} was replaced", dir.display())));
    }
    Ok(())
}

/// Remove what `dir` holds and keep `dir`.
pub(crate) fn empty(dir: &Path) -> Result<(), Error> {
    for entry in std::fs::read_dir(dir).map_err(|error| Error::io(dir, error))? {
        let entry = entry.map_err(|error| Error::io(dir, error))?;
        let path = entry.path();
        let io = |error| Error::io(&path, error);
        if entry.file_type().map_err(io)?.is_dir() {
            std::fs::remove_dir_all(&path).map_err(io)?;
        } else {
            std::fs::remove_file(&path).map_err(io)?;
        }
    }
    Ok(())
}

/// A loop worker's clone after its claim, tried twice. cm creates the folder itself and holds
/// it open, so it can tell its own from one that was there before or took its place. On a
/// failure, whether the folder is still this launch's own and Git left a clone in it.
pub(crate) fn clone_claimed(
    dir: &Path,
    origin: &str,
    reference: Option<&Path>,
) -> Result<(), (Error, bool)> {
    let own = NewClone::create(dir).map_err(|error| (error, false))?;
    let clear = || own.as_ref().map_or(Ok(()), NewClone::clear);
    crate::git::clone_twice(dir, origin, reference, clear)
        .map_err(|error| (error, own.is_some_and(NewClone::holds_clone)))
}

/// Only the call that created the directory can discard it. An interrupted call
/// leaves the clone for a retry, even while it still has a pending checkout.
pub(crate) struct NewClone {
    dir: PathBuf,
    lock: FileLock,
}

impl NewClone {
    /// None if something is at `dir` already.
    fn create(dir: &Path) -> Result<Option<Self>, Error> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent).map_err(|error| Error::io(parent, error))?;
        }
        match std::fs::create_dir(dir) {
            Ok(()) => Ok(Some(Self {
                dir: dir.to_owned(),
                lock: lock_pending(dir)?,
            })),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
            Err(error) => Err(Error::io(dir, error)),
        }
    }

    fn check(&self) -> Result<(), Error> {
        let current = self.dir.symlink_metadata();
        check_locked(
            &self.dir,
            &self.lock,
            current.map_err(|error| Error::io(&self.dir, error))?,
        )
    }

    fn clear(&self) -> Result<(), Error> {
        self.check()?;
        empty(&self.dir)
    }

    /// Git leaves a clone whose checkout failed, and nothing in the folder otherwise. Then the
    /// folder goes too, as it would have if Git had created it.
    fn holds_clone(self) -> bool {
        match self.check() {
            Ok(()) => std::fs::remove_dir(&self.dir).is_err(),
            Err(error) => {
                eprintln!("cm: {error}");
                false
            }
        }
    }

    pub(crate) fn discard(self) {
        if let Err(error) = self.remove() {
            eprintln!("cm: could not remove unused clone: {error}");
        }
    }

    fn remove(self) -> Result<(), Error> {
        let io = |error| Error::io(&self.dir, error);
        self.check()?;
        for entry in std::fs::read_dir(&self.dir).map_err(io)? {
            if entry.map_err(io)?.file_name() != ".git" {
                return Err(Error::Input(format!("{} is in use", self.dir.display())));
            }
        }
        // Never expose a partially deleted .git to a retry after interruption.
        let id = Id::random().map_err(|error| Error::Input(format!("no randomness: {error}")))?;
        let unused = self.dir.with_file_name(format!(".cm-unused-{id}"));
        std::fs::rename(&self.dir, &unused).map_err(io)?;
        let io = |error| Error::io(&unused, error);
        check_locked(&unused, &self.lock, unused.symlink_metadata().map_err(io)?)?;
        std::fs::remove_dir_all(&unused).map_err(io)
    }
}

/// Says which repository a failed clone was of, and from where.
pub(crate) fn unprepared(repository: &str, origin: &str) -> impl FnOnce(Error) -> Error {
    move |why| Error::CloneSetup {
        repository: repository.to_owned(),
        origin: uncredentialed(origin),
        why: Box::new(why),
    }
}

/// Clone only into a new folder. Git records that it has yet to populate the checkout so
/// a resumed launch can finish setup without mistaking the empty index for local edits.
pub(crate) fn clone_for_work(
    dir: &Path,
    origin: &str,
    reference: Option<&Path>,
) -> Result<NewClone, Error> {
    let dir = std::path::absolute(dir).map_err(|error| Error::io(dir, error))?;
    let parent = dir
        .parent()
        .ok_or_else(|| Error::Input(format!("{} has no parent for a clone", dir.display())))?;
    std::fs::create_dir_all(parent).map_err(|error| Error::io(parent, error))?;
    std::fs::create_dir(&dir).map_err(|error| Error::io(&dir, error))?;
    let lock = lock_pending(&dir)?;
    let shown = format!("git clone into {}", dir.display());
    let mut clone = crate::git::base_command(parent);
    clone
        .args(["clone", "--no-local", "--no-checkout", "--config"])
        .arg(format!("{PENDING_CHECKOUT}=true"));
    crate::git::borrow(&mut clone, reference);
    let cloned = clone
        .args(["--", origin])
        .arg(&dir)
        .start(&shown, Mode::run(Class::Network))
        .map_err(Error::from)
        .and_then(|out| {
            if out.status.success() {
                return Ok(());
            }
            Err(Error::Tool {
                command: shown,
                why: format!("{}: {}", out.status, crate::git::stderr(&out)),
            })
        });
    if cloned.is_err()
        && let Err(error) = std::fs::remove_dir(&dir)
    {
        eprintln!("cm: {}", Error::io(&dir, error));
    }
    cloned.map(|()| NewClone { dir, lock })
}

fn pending_checkout(dir: &Path) -> Result<bool, Error> {
    holds(
        dir,
        &["config", "--local", "--get", PENDING_CHECKOUT, "^true$"],
    )
}

pub(crate) fn finished_checkout(dir: &Path) -> Result<(), Error> {
    git(dir, &["config", "--local", "--unset", PENDING_CHECKOUT]).map(drop)
}

const INDEX_ENTRIES: [&str; 3] = ["ls-files", "-v", "-z"];

/// Refuse unresolved conflicts and tracked files on disk whose index entries tell Git
/// to skip them (assume-unchanged or skip-worktree), since `status` and `add` would miss
/// an edit. A skipped file absent from disk belongs to a sparse checkout.
fn check_index(dir: &Path, entries: &[u8]) -> Result<(), Error> {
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
    Ok(())
}

fn dirty(dir: &Path) -> Result<bool, Error> {
    check_index(dir, &crate::git::bytes(dir, &INDEX_ENTRIES)?)?;
    let status = ["status", "--porcelain", "-z", "--untracked-files=all"];
    Ok(!crate::git::bytes(dir, &status)?.is_empty())
}

const REBASED: &str = ".cm/rebased.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rebased {
    before: Vec<Oid>,
    onto: Oid,
    pushed: Oid,
}

pub(crate) fn record_rebases(dir: &Path, before: Vec<Oid>, onto: Oid, pushed: &Oid) {
    let record = Rebased {
        before,
        onto,
        pushed: pushed.clone(),
    };
    if let Err(error) = crate::setup::write(&dir.join(REBASED), &record) {
        tracing::warn!("cm: cannot record rebases for cleanup: {error}");
    }
}

/// Excluding a tip from rev-list excludes its whole ancestry. Account for every
/// commit outside main, in order, including attempts superseded by a push retry.
pub(crate) fn rebased(dir: &Path, main: &Oid) -> Result<Vec<Oid>, Error> {
    use std::os::unix::fs::OpenOptionsExt;

    // Only a regular file in this checkout can vouch for a rebase. Opening
    // a pipe must not block the loop before we can check its type.
    let path = dir.join(REBASED);
    let io = |e| Error::io(&path, e);
    let file = match std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ELOOP)) => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(io(e)),
    };
    if !file.metadata().map_err(io)?.is_file() {
        return Ok(Vec::new());
    }
    let record: Rebased = serde_json::from_reader(std::io::BufReader::new(file))
        .map_err(|e| Error::Input(format!("{}: {e}", path.display())))?;
    if !crate::git::ancestor(dir, &record.pushed, main)? {
        return Ok(Vec::new());
    }
    let patches = |base: &Oid, head: &Oid| {
        git(dir, &["rev-list", "--parents", &format!("{base}..{head}")])?
            .lines()
            .map(|line| {
                let (commit, parent) = line
                    .split_once(' ')
                    .ok_or_else(|| Error::Input(format!("no parent for {line}")))?;
                let parent = Oid::parse(parent).map_err(Error::Input)?;
                let commit = Oid::parse(commit).map_err(Error::Input)?;
                patch_id(dir, &parent, &commit, false)
            })
            .collect::<Result<Vec<_>, Error>>()
    };
    let published = patches(&record.onto, &record.pushed)?;
    for old in &record.before {
        if patches(main, old)? != published {
            return Ok(Vec::new());
        }
    }
    Ok(record.before)
}

pub(crate) fn disposable(dir: &Path, direct: bool) -> Result<crate::git::Publication, Error> {
    check_changes(dir)?;
    check_operations(dir, OperationCheck::Submit)?;
    crate::git::publication(dir, direct)
}

/// A clean status alone can miss hidden edits or an unreadable directory.
pub(crate) fn check_changes(dir: &Path) -> Result<(), Error> {
    check_index(dir, &crate::git::bytes(dir, &INDEX_ENTRIES)?)?;
    let args = [
        "--no-optional-locks",
        "status",
        "--porcelain",
        "-z",
        "--untracked-files=all",
        "--ignore-submodules=none",
        "--no-renames",
    ];
    let status = crate::git::run(dir, &args)?;
    if !status.status.success() || !status.stderr.is_empty() {
        return Err(Error::Tool {
            command: "git status".into(),
            why: format!("{}: {}", status.status, crate::git::stderr(&status)),
        });
    }
    // Only the untracked records we leave in place are exempt.
    if let Some(change) = status
        .stdout
        .split(|b| *b == 0)
        .find(|line| !line.is_empty() && !line.starts_with(b"?? .cm/"))
    {
        let why = if change.starts_with(b"??") {
            "untracked files"
        } else {
            "uncommitted changes"
        };
        return Err(Error::Input(why.into()));
    }
    // Status skips untracked files inside an uninitialized gitlink, even
    // with --ignore-submodules=none. A fresh clone leaves that directory empty.
    let entries = crate::git::bytes(dir, &["ls-files", "--stage", "-z"])?;
    for entry in entries
        .split(|b| *b == 0)
        .filter(|e| e.starts_with(b"160000 "))
    {
        let path = entry
            .splitn(2, |b| *b == b'\t')
            .nth(1)
            .ok_or_else(|| Error::Input("missing submodule path in git ls-files".into()))?;
        let path = dir.join(OsStr::from_bytes(path));
        let mut files = std::fs::read_dir(&path).map_err(|e| Error::io(&path, e))?;
        if files
            .next()
            .transpose()
            .map_err(|e| Error::io(&path, e))?
            .is_some()
        {
            return Err(Error::Input(format!(
                "files in submodule {}",
                path.display()
            )));
        }
    }
    // Deinit removes the checkout but leaves its private branches here.
    let modules = dir.join(".git/modules");
    if std::fs::exists(&modules).map_err(|e| Error::io(&modules, e))? {
        return Err(Error::Input("unverified submodule repositories".into()));
    }
    Ok(())
}

/// What a Git operation in progress leaves: a path in the Git folder, or a ref (`true`),
/// which a reftable repository keeps in no file. Then how its worker ends it, and the one
/// ordinary ending setup tries once on one an ended claim left. `git am` and `git rebase
/// --apply` share `rebase-apply`, and only `git am` marks it `applying`: that row comes first.
const IN_PROGRESS: &[(&str, bool, &str, [&str; 2])] = &[
    (
        "rebase-merge",
        false,
        "git rebase --continue or --abort",
        ["rebase", "--abort"],
    ),
    (
        "rebase-apply/applying",
        false,
        "git am --continue or --abort",
        ["am", "--abort"],
    ),
    (
        "rebase-apply",
        false,
        "git rebase --continue or --abort",
        ["rebase", "--abort"],
    ),
    (
        "MERGE_HEAD",
        false,
        "git merge --continue or --abort",
        ["merge", "--abort"],
    ),
    (
        "CHERRY_PICK_HEAD",
        true,
        "git cherry-pick --continue or --abort",
        ["cherry-pick", "--abort"],
    ),
    (
        "REVERT_HEAD",
        true,
        "git revert --continue or --abort",
        ["revert", "--abort"],
    ),
    (
        "sequencer",
        false,
        "git cherry-pick --quit or git revert --quit",
        ["cherry-pick", "--quit"],
    ),
    ("BISECT_LOG", false, "git bisect reset", ["bisect", "reset"]),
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

enum OperationCheck {
    Submit,
    Retry,
}

enum MergeState {
    Absent,
    InProgress,
}

/// Only a retry can leave a merge behind. Keep checking for other operations
/// even when MERGE_HEAD is present, for example during a bisect.
fn check_operations(dir: &Path, check: OperationCheck) -> Result<MergeState, Error> {
    let mut merge = MergeState::Absent;
    for &(mark, is_ref, ends, _) in IN_PROGRESS {
        if let Some(what) = marked(dir, mark, is_ref)? {
            if mark == "MERGE_HEAD" && matches!(check, OperationCheck::Retry) {
                merge = MergeState::InProgress;
                continue;
            }
            return Err(Error::Input(format!(
                "{what} says a Git operation is in progress: end it with {ends}, then submit again"
            )));
        }
    }
    Ok(merge)
}

/// Before a submit commits or pushes anything: no Git operation is in progress in the
/// worktree, whoever started it, since `HEAD` is then not the worker's result; and `HEAD`
/// is where the claim put it, detached for a direct card and on its branch otherwise.
pub fn idle(dir: &Path, branch: Option<&str>) -> Result<(), Error> {
    check_operations(dir, OperationCheck::Submit)?;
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
/// progress gets its ordinary ending if safe, and changes not on the card's branch are
/// stashed under a name holding the ended claim's card, so none is carried into this card's
/// commit. Where Git refuses either, or the stash leaves anything Git shows, the error gives
/// the claim back, and the folder waits for a person to clean it.
/// A merge gets a fresh clone and returns the origin tip to guard its push.
pub fn check_out(
    dir: &Path,
    file: &ClaimFile,
    pending: bool,
    manual: bool,
    direct_base: Option<Oid>,
    attempt_roots: &[PathBuf],
) -> Result<Option<Oid>, Error> {
    let place = match direct_base {
        Some(commit) => {
            if !pending {
                fetched(dir, &commit)?;
            }
            Place::Detached {
                commit,
                scratch: false,
            }
        }
        None => file.place()?,
    };
    let target = match place {
        Place::Merge(target, accepted) => {
            let name = &target.branch;
            let tip = crate::git::remote_tip(dir, name)?;
            if tip != accepted && !merge_history(dir, &accepted, &tip, &file.tip)? {
                return Err(Error::Input(format!(
                    "origin's {name} is at {tip}, which is neither the accepted head {accepted} nor based on a merge of main into it"
                )));
            }
            git(dir, &["checkout", "--quiet", "-b", name, tip.as_str()])?;
            return Ok(Some(tip));
        }
        Place::Branch(target) => {
            if pending {
                // Populate the empty checkout before looking for an existing branch.
                let commit = if target.base.is_none() {
                    file.tip.clone()
                } else {
                    based(target)?
                };
                fetched(dir, &commit)?;
                detach(dir, &commit, false)?;
            }
            retry::keep(dir, file, target, attempt_roots)?;
            target
        }
        Place::Detached { commit, scratch } => {
            if scratch {
                in_origin(dir, &commit)?;
            } else if pending {
                fetched(dir, &commit)?;
            } else {
                finish_previous(dir, file, None)?;
            }
            detach(dir, &commit, scratch && !pending)?;
            return Ok(None);
        }
    };
    let here = finish_previous(dir, file, Some(&target.branch))?;
    let name = target.branch.as_str();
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
            // A kitless claim can omit the base, even on replay in an existing checkout.
            let base = if manual && target.base.is_none() {
                file.tip.clone()
            } else {
                fetched(dir, &based(target)?)?
            };
            git(dir, &["checkout", "--quiet", "-b", name, base.as_str()])?;
        }
    }
    Ok(None)
}

/// AUTO_MERGE describes just the current conflict. An abort rolls the
/// whole sequence back, including any resolutions already committed.
fn check_rollback(dir: &Path, mark: &str, operation: &str) -> Result<(), Error> {
    let git_dir = PathBuf::from(git(dir, &["rev-parse", "--absolute-git-dir"])?);
    let read = |path: &Path| {
        let text = std::fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
        Oid::parse(text.trim_end())
            .map_err(|why| Error::Input(format!("{}: {why}", path.display())))
    };
    let head = crate::git::head(dir)?;
    let start = match operation {
        "rebase" => read(&git_dir.join(mark).join("onto"))?,
        "am" => Oid::parse(&git(dir, &["show-ref", "--verify", "--hash", "ORIG_HEAD"])?)
            .map_err(Error::Input)?,
        // A single cherry-pick or revert has no sequencer and resets to HEAD.
        _ => {
            let state = git_dir.join("sequencer");
            if state.try_exists().map_err(|e| Error::io(&state, e))? {
                read(&state.join("head"))?
            } else {
                head.clone()
            }
        }
    };
    if head != start {
        return Err(Error::Input(format!(
            "aborting could discard earlier steps since {start}"
        )));
    }
    let restore = if operation == "rebase" {
        read(&git_dir.join(mark).join("orig-head"))?
    } else {
        head
    };
    check_restored_paths(dir, &restore)?;
    if operation == "revert" {
        check_revert_index(dir)?;
    }
    Ok(())
}

/// A path removed from the index can be recreated, even as an ignored file.
/// Check only paths the abort would bring back, including obstructing parents.
fn check_restored_paths(dir: &Path, restore: &Oid) -> Result<(), Error> {
    let deleted = crate::git::bytes(
        dir,
        &[
            "diff",
            "--cached",
            "--no-renames",
            "--name-only",
            "-z",
            "--diff-filter=D",
            "--ignore-submodules=none",
            restore.as_str(),
            "--",
        ],
    )?;
    for name in deleted.split(|b| *b == 0).filter(|name| !name.is_empty()) {
        let path = Path::new(OsStr::from_bytes(name));
        let restored = dir.join(path);
        let mut current = dir.to_owned();
        for part in path {
            current.push(part);
            match current.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                Err(e) => return Err(Error::io(&current, e)),
                Ok(meta) if meta.is_dir() && current != restored => (),
                Ok(_) => {
                    return Err(Error::Input(format!(
                        "aborting could overwrite {}",
                        current.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

/// A single revert -n leaves the same marks as a normal revert. Its snapshot
/// includes pre-existing staged edits. Require the clean entries and our side
/// of each conflict (stage 2) to match HEAD, including modes and deletions.
fn check_revert_index(dir: &Path) -> Result<(), Error> {
    let index = crate::git::bytes(
        dir,
        &[
            "ls-files",
            "-z",
            "--format=%(stage) %(objectmode) %(objectname)%x09%(path)",
        ],
    )?;
    let head = crate::git::bytes(
        dir,
        &[
            "ls-tree",
            "-rz",
            "--format=%(objectmode) %(objectname)%x09%(path)",
            "HEAD",
        ],
    )?;
    let ours = index.split(|b| *b == 0).filter_map(|entry| {
        entry
            .strip_prefix(b"0 ")
            .or_else(|| entry.strip_prefix(b"2 "))
    });
    if !ours.eq(head.split(|b| *b == 0).filter(|entry| !entry.is_empty())) {
        return Err(Error::Input(
            "the index may include work staged before the revert".into(),
        ));
    }
    Ok(())
}

/// Even a successful abort can erase an unstaged resolution. Check both the
/// working files and the index against Git's conflict snapshot first.
fn abort(dir: &Path, mark: &str, end: &[&str; 2]) -> Result<(), Error> {
    let operation = end[0];
    let refuse = |why: &str| {
        Error::Input(format!(
            "{why}. Finish or put aside the {operation} in {} before retrying",
            dir.display()
        ))
    };
    let failed = |error: Error| refuse(&format!("cannot compare with AUTO_MERGE: {error}"));
    // A branch or tag named AUTO_MERGE cannot stand in for a missing snapshot.
    let snapshot = crate::git::run(dir, &["show-ref", "--exists", "AUTO_MERGE"]).map_err(failed)?;
    if !snapshot.status.success() {
        let why = format!(
            "cannot compare with AUTO_MERGE: {}",
            crate::git::stderr(&snapshot)
        );
        // Plain am can stop before applying anything, with no conflict snapshot.
        // Only a missing ref (exit 2) and a clean checkout allow that abort.
        if operation != "am" || snapshot.status.code() != Some(2) {
            return Err(refuse(&why));
        }
        check_changes(dir).map_err(|error| refuse(&format!("{why}: {error}")))?;
    } else {
        // Unmerged paths have no stage zero to compare, so exclude them only
        // from the index comparison. The first diff checks their working files.
        for extra in [&[][..], &["--cached", "--diff-filter=u"]] {
            let mut args = vec![
                "--no-optional-locks",
                "diff",
                "--quiet",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
            ];
            args.extend_from_slice(extra);
            args.extend(["AUTO_MERGE", "--"]);
            if !holds(dir, &args).map_err(failed)? {
                return Err(refuse("changes since AUTO_MERGE"));
            }
        }
    }
    // Staging the survivor of a modify/delete conflict changes neither diff.
    // Git records the conflict stages it replaced in the index's resolve-undo data.
    if !crate::git::bytes(dir, &["ls-files", "--resolve-undo", "-z"])
        .map_err(failed)?
        .is_empty()
    {
        return Err(refuse("the index records a conflict resolution"));
    }
    if operation != "merge" {
        check_rollback(dir, mark, operation).map_err(|error| refuse(&error.to_string()))?;
    }
    git(dir, end)
        .map(drop)
        .map_err(|error| refuse(&error.to_string()))
}

/// End previous operations. Stash changes only when switching branches or detaching.
/// A scratch checkout and a fresh merge clone never need this step.
fn finish_previous(dir: &Path, file: &ClaimFile, branch: Option<&str>) -> Result<bool, Error> {
    for &(mark, is_ref, _, end) in IN_PROGRESS {
        if marked(dir, mark, is_ref)?.is_some() {
            if end[1] == "--abort" {
                abort(dir, mark, &end)?;
            } else {
                git(dir, &end)?;
            }
        }
    }
    let here = match branch {
        Some(name) => git(dir, &["branch", "--show-current"])? == name,
        None => false,
    };
    if !here && dirty(dir)? {
        let ended = match ClaimFile::read(dir) {
            Ok(previous) => format!("card {}", previous.card),
            Err(Error::Io { why, .. }) if why.kind() == std::io::ErrorKind::NotFound => {
                "no claim cm recorded".to_owned()
            }
            Err(error) => {
                eprintln!("cm: reading the earlier claim for the stash: {error}");
                "no claim cm recorded".to_owned()
            }
        };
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
    Ok(here)
}

/// The first step beyond the accepted head must merge main into it. Follow first
/// parents on both branches so a sibling merged into main cannot stand in for main.
pub(crate) fn merge_history(
    dir: &Path,
    accepted: &Oid,
    head: &Oid,
    main: &Oid,
) -> Result<bool, Error> {
    let history = git(
        dir,
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            "--parents",
            &format!("{accepted}..{head}"),
        ],
    )?;
    let Some(first_commit) = history.lines().next() else {
        return Ok(false);
    };
    let mut parents = first_commit.split_whitespace().skip(1);
    match (parents.next(), parents.next(), parents.next()) {
        (Some(first), Some(second), None) if first == accepted.as_str() => {
            // Allow older main tips, excluding everything already in the accepted head.
            let mainline = git(
                dir,
                &["rev-list", "--first-parent", &format!("{accepted}..{main}")],
            )?;
            Ok(mainline.lines().any(|commit| commit == second))
        }
        _ => Ok(false),
    }
}

/// `commit`, fetched from origin by its id, and read back as that commit.
fn fetched(dir: &Path, commit: &Oid) -> Result<Oid, Error> {
    crate::git::fetch(dir, commit.as_str())?;
    peeled(dir, commit)
}

/// `commit`, already fetched, read back as that commit.
fn peeled(dir: &Path, commit: &Oid) -> Result<Oid, Error> {
    let peeled = crate::git::commit(dir, commit.as_str())?;
    match peeled == *commit {
        true => Ok(peeled),
        false => Err(Error::Input(format!(
            "{commit} is not a commit: Git reads it as {peeled}"
        ))),
    }
}

/// What Git prints when origin refuses to send an object it does not hold: protocol v2's
/// `upload-pack: not our ref`, and protocol v0's refusal of an unadvertised object.
const REFUSED: [&str; 2] = [
    "upload-pack: not our ref",
    "does not allow request for unadvertised object",
];

/// `commit`, which a review, preflight or another scratch checkout lays out, fetched from
/// origin by its id. Only when the fetch fails with origin's own refusal of the object does
/// the error say origin lacks it, keeping the fetch's error. Any other failure (the network,
/// a lock, a fetch cut short) is returned as it is, and the claim is set up again.
fn in_origin(dir: &Path, commit: &Oid) -> Result<Oid, Error> {
    match crate::git::fetch(dir, commit.as_str()) {
        Err(error @ Error::Tool { .. })
            if REFUSED.iter().any(|r| error.to_string().contains(r)) =>
        {
            return Err(Error::NotInOrigin {
                commit: commit.to_string(),
                origin: git(dir, &["remote", "get-url", "origin"]).map_or_else(
                    |error| format!("origin ({error})"),
                    |url| uncredentialed(&url),
                ),
                why: Box::new(error),
            });
        }
        fetch => fetch?,
    }
    peeled(dir, commit)
}

/// `HEAD` detached at `commit`, which must then be `HEAD`. A scratch worktree, which the
/// caller has fetched to it, is reset: what a killed worker left there goes.
fn detach(dir: &Path, commit: &Oid, scratch: bool) -> Result<(), Error> {
    match scratch {
        true => {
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

/// A draft has no claim. Fetch only the requested history into an empty scratch repository.
pub(crate) fn draft_checkout(dir: &Path, origin: &str, base: Option<&Oid>) -> Result<Oid, Error> {
    git(dir, &["init", "--quiet"])?;
    git(dir, &["remote", "add", "origin", origin])?;
    let commit = match base {
        Some(oid) => in_origin(dir, oid)?,
        None => crate::git::main_tip(dir)?,
    };
    detach(dir, &commit, false)?;
    Ok(commit)
}

/// Step 4: `.cm/` after the checkout, holding the packet, the result's schema and the claim,
/// and no result from an earlier run. Git ignores it through `info/exclude`, and through a
/// `.gitignore` of its own, since a repository's outranks `info/exclude` and a merge can bring
/// one in. Every worktree of the clone reads `info/exclude`, so its line is `/.cm/`, anchored:
/// the `.cm/` an earlier cm wrote hides new files under a repository's own `.cm/` folders, and
/// is replaced, every other line kept, by a rename, so no Git reading the file sees it part
/// written.
pub fn lay_out(dir: &Path, file: &ClaimFile, packet: &str) -> Result<(), Error> {
    lay_out_packet(dir, file.card_kind, packet)?;
    // Last, since a claim skips the setup when this file names it.
    let path = dir.join(CLAIM);
    std::fs::write(&path, pretty(file)?).map_err(|e| Error::io(&path, e))
}

/// Has Git ignore `line` in every worktree of the clone `dir` is in, unless it does already.
pub(crate) fn exclude(dir: &Path, line: &str) -> Result<(), Error> {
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
    if lines
        .clone()
        .any(|listed| listed.trim_ascii() == line.as_bytes())
    {
        return Ok(());
    }
    let mut kept = Vec::new();
    for line in lines.filter(|line| line.trim_ascii() != b".cm/") {
        kept.extend_from_slice(line.strip_suffix(b"\n").unwrap_or(line));
        kept.push(b'\n');
    }
    kept.extend_from_slice(line.as_bytes());
    kept.push(b'\n');
    if let Some(parent) = exclude.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
    }
    let fresh = exclude.with_extension(format!("cm-{}", std::process::id()));
    std::fs::write(&fresh, kept).map_err(|e| Error::io(&fresh, e))?;
    std::fs::rename(&fresh, &exclude).map_err(|e| Error::io(&exclude, e))
}

pub(crate) fn lay_out_packet(dir: &Path, kind: CardKind, packet: &str) -> Result<(), Error> {
    exclude(dir, "/.cm/")?;
    let cm = dir.join(".cm");
    std::fs::create_dir_all(&cm).map_err(|e| Error::io(&cm, e))?;
    let put = |name: &str, text: String| {
        let path = dir.join(name);
        std::fs::write(&path, text).map_err(|e| Error::io(&path, e))
    };
    // The deepest `.gitignore` decides, so none of the repository's can show these files.
    put(".cm/.gitignore", "*\n".to_owned())?;
    if !crate::git::ignored(dir, ".cm")? {
        return Err(Error::Input(
            "Git does not ignore .cm/ after its own .gitignore names all of it".to_owned(),
        ));
    }
    put(PACKET, packet.to_owned())?;
    put(SCHEMA, pretty(&crate::harness::schema(kind))?)?;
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

/// Before a push of `head`: no commit beyond main's `tip` holds a file from `.cm/`, where cm puts
/// the claim's own and Claude's settings, which can hold a secret. Git ignores the folder, but
/// `git add --force` takes any file of it, and a push can't be undone.
pub(crate) fn unleaked(dir: &Path, tip: &Oid, head: &Oid) -> Result<(), Error> {
    let range = format!("{tip}..{head}");
    let args = ["rev-list", "--full-history", &range, "--", ".cm"];
    match git(dir, &args)?.lines().next() {
        None => Ok(()),
        Some(commit) => Err(Error::Input(format!(
            "commit {commit} holds the claim's own files from .cm/, which are never pushed: nothing was"
        ))),
    }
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
    let out = crate::git::command(dir, Class::Local)?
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
    gh_fed(dir, class, args, None)
}

fn gh_fed(
    dir: &Path,
    class: Class,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Result<(String, Output), Error> {
    let mut command = format!(
        "gh {}",
        args.iter().take(2).copied().collect::<Vec<_>>().join(" ")
    );
    // `--method` tells the calls on one REST path apart.
    if let Some(at) = args.iter().position(|a| matches!(*a, "-R" | "--method")) {
        command = format!(
            "{command} {} {}",
            args[at],
            args.get(at + 1).copied().unwrap_or_default()
        );
    }
    let out = Spec::new("gh")
        .current_dir(dir)
        .env_remove("GH_REPO")
        .env_remove("GH_FORCE_TTY")
        .env_remove("CLICOLOR_FORCE")
        // Set and empty, it also turns off `DEBUG`: with either, `gh` prints its requests,
        // a download's signed address among them.
        .env("GH_DEBUG", "")
        .args(args)
        .start(
            &command,
            Mode::Run {
                class,
                shorter: None,
                stdin,
            },
        )?;
    Ok((command, out))
}

/// `gh` run in the worktree, with none of the variables that pick another repository or
/// decorate what it prints. Each call names its repository, by `-R`, a pull request's
/// address or a REST path. A failure names the subcommand and that repository, never every
/// argument.
pub fn gh(dir: &Path, class: Class, args: &[&str]) -> Result<String, Error> {
    let (command, out) = gh_output(dir, class, args)?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned()),
        false => Err(Error::Tool {
            command,
            why: complaint(&out),
        }),
    }
}

fn complaint(out: &Output) -> String {
    match String::from_utf8_lossy(&out.stderr).trim() {
        "" => out.status.to_string(),
        why => why.to_owned(),
    }
}

/// One REST call through `gh api`, on `path` under `repo`, at `repo`'s own host: without
/// `--hostname`, `gh` would ask the one `GH_HOST` names, or github.com. GraphQL is not asked: the
/// proxy a cloud session reaches GitHub through refuses it. `body` goes on standard input, so no
/// title or description is ever an argument. `gh` prints only the message of a refusal, such as
/// `Validation Failed`: what was invalid is in the answer's `errors`, so they are kept.
fn rest<T: serde::de::DeserializeOwned + Serialize>(
    dir: &Path,
    repo: &Destination,
    class: Class,
    (method, path): (&str, &str),
    fields: &[&str],
    body: Option<&serde_json::Value>,
) -> Result<T, Error> {
    let (path, host) = (format!("{}{path}", repo.path()), host_of(&repo.shown));
    let mut args = vec!["api", &path, "--method", method, "--hostname", &host];
    for field in fields {
        args.extend(["-f", field]);
    }
    let body = body.map(serde_json::Value::to_string);
    if body.is_some() {
        args.extend(["--input", "-"]);
    }
    let (command, out) = gh_fed(dir, class, &args, body.as_deref().map(str::as_bytes))?;
    if !out.status.success() {
        let mut why = complaint(&out);
        if let Ok(Refusal { errors }) = serde_json::from_slice(&out.stdout) {
            why = format!("{why}: {errors}");
        }
        return Err(Error::Tool { command, why });
    }
    // An answer, though unreadable: only a command that failed is an `Error::Tool`, tried again.
    crate::strict::subset(&out.stdout)
        .map_err(|e| Error::Input(format!("{command}: its answer does not read: {e}")))
}

#[derive(Deserialize)]
struct Refusal {
    errors: serde_json::Value,
}

/// A pull request as REST gives it, in a list or alone.
#[derive(Deserialize, Serialize)]
struct Pull {
    number: u64,
    html_url: String,
    state: Listed,
    merged_at: Option<String>,
    title: String,
    /// `null` for a pull request without a description.
    body: Option<String>,
    head: Head,
    base: Base,
}

/// REST's own two states: a merged pull request is `closed`, with `merged_at` set.
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Listed {
    Open,
    Closed,
}

#[derive(Deserialize, Serialize)]
struct Head {
    #[serde(rename = "ref")]
    branch: String,
    sha: String,
    /// `null` once the fork it came from is deleted.
    repo: Option<Repository>,
}

#[derive(Deserialize, Serialize)]
struct Base {
    repo: Repository,
}

#[derive(Deserialize, Serialize, PartialEq)]
struct Repository {
    full_name: String,
}

#[derive(Deserialize, Serialize)]
struct RepositoryView {
    default_branch: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PullState {
    Open,
    Closed,
    Merged,
}

impl std::fmt::Display for PullState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Open => "OPEN",
            Self::Closed => "CLOSED",
            Self::Merged => "MERGED",
        })
    }
}

impl Pull {
    fn state(&self) -> PullState {
        match (self.state, &self.merged_at) {
            (Listed::Open, _) => PullState::Open,
            (Listed::Closed, None) => PullState::Closed,
            (Listed::Closed, Some(_)) => PullState::Merged,
        }
    }

    /// Whether its branch is in another repository than the one it is for. A deleted fork is.
    fn is_cross_repository(&self) -> bool {
        self.head.repo.as_ref() != Some(&self.base.repo)
    }

    fn body(&self) -> &str {
        self.body.as_deref().unwrap_or_default()
    }
}

/// The owner and name a remote's URL ends in: `https://host/o/r.git`, `git@host:o/r`, a path.
pub(crate) fn repository_of(url: &str) -> String {
    let url = url.trim_end_matches('/');
    let url = url.strip_suffix(".git").unwrap_or(url);
    let mut parts = url.rsplit(['/', ':']);
    let name = parts.next().unwrap_or_default();
    format!("{}/{name}", parts.next().unwrap_or_default())
}

/// The host a remote's URL names, as `gh` knows it: without a login, a port or `www.`. A path is
/// on this machine, so no other host is ever asked about it.
fn host_of(url: &str) -> String {
    let authority = match url.split_once("://") {
        Some((_, rest)) => rest.split('/').next().unwrap_or_default(),
        // Git's rule for `git@host:o/r`: a colon before any slash.
        None => match url.split_once(':') {
            Some((login, _)) if !login.contains('/') => login,
            _ => "",
        },
    };
    let host = authority.rsplit('@').next().unwrap_or_default();
    let host = host
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match host.strip_prefix("www.").unwrap_or(&host) {
        "" => "localhost".to_owned(),
        host => host.to_owned(),
    }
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

/// Pushes `head` to `branch` on `to` alone, however origin's push URLs have changed since
/// `to` was read.
pub fn push_to(
    dir: &Path,
    to: &Destination,
    branch: &str,
    head: &Oid,
    start: Option<&Oid>,
) -> Result<(), Error> {
    crate::git::push_to(dir, &to.url, &to.shown, branch, head, start)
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
    /// The REST path of the repository, which `gh api` reads in place of a URL.
    fn path(&self) -> String {
        format!("repos/{}", repository_of(&self.shown))
    }

    pub(crate) fn confirm_merge_on_origin(&self, dir: &Path) -> Result<(), Error> {
        require_fetch_url(dir, &self.url, &self.shown, "a merge submission")
    }
}

/// Every pull request of `repo` from its own branch `name`, newest first, whatever its state.
/// One page holds more than any card's branch has had.
fn listed(dir: &Path, repo: &Destination, name: &str) -> Result<Vec<Pull>, Error> {
    let repository = repository_of(&repo.shown);
    let owner = repository.split('/').next().unwrap_or_default();
    let head = format!("head={owner}:{name}");
    let mut pulls: Vec<Pull> = rest(
        dir,
        repo,
        Class::Local,
        ("GET", "/pulls"),
        &[&head, "state=all", "per_page=100"],
        None,
    )?;
    pulls.retain(|pull| !pull.is_cross_repository());
    Ok(pulls)
}

fn read_pull(dir: &Path, repo: &Destination, number: u64) -> Result<Pull, Error> {
    let path = format!("/pulls/{number}");
    rest(dir, repo, Class::Local, ("GET", &path), &[], None)
}

/// Fetch the open pull request's exact head. The checkout can include local work
/// from an interrupted build, and the branch can move after the forge answers.
pub(crate) fn pull_head(dir: &Path, target: &Target) -> Result<Option<Oid>, Error> {
    let repo = forge_repo(dir)?;
    let open = |pull: &Pull| {
        pull.state() == PullState::Open
            && pull.head.branch == target.branch
            && !pull.is_cross_repository()
    };
    let pull = match target.pull {
        Some(number) => Some(read_pull(dir, &repo, number)?).filter(open),
        None => listed(dir, &repo, &target.branch)?.into_iter().find(open),
    };
    let Some(pull) = pull else {
        return Ok(None);
    };
    let head = Oid::parse(&pull.head.sha)
        .map_err(|why| Error::Input(format!("pull request #{} head: {why}", pull.number)))?;
    fetched(dir, &head).map(Some)
}

/// Before the card's branch is pushed: the number of the open pull request of the branch
/// `name` in `repo` that the list proposes, the one at `head` if any. With none open, a closed
/// one that was not merged is a person's close, which stands: the submit stops there and opens
/// no other. The list failing stops the submit while nothing is published.
pub fn proposed(
    dir: &Path,
    repo: &Destination,
    name: &str,
    head: &Oid,
) -> Result<Option<u64>, Error> {
    let listed = listed(dir, repo, name)?;
    let in_state = |state| listed.iter().filter(move |p| p.state() == state);
    let chosen = in_state(PullState::Open)
        .find(|p| p.head.sha == head.as_str())
        .or(in_state(PullState::Open).next());
    match (chosen, in_state(PullState::Closed).next()) {
        (Some(pull), _) => Ok(Some(pull.number)),
        (None, Some(closed)) => Err(Error::Input(format!(
            "the pull request {} of {name} was closed without a merge, and a close stands: cm opens no other for the card, so ask with `cm ask`",
            closed.html_url
        ))),
        (None, None) => Ok(None),
    }
}

/// Before the card's branch is pushed: the pull request the card adopts, read by its number,
/// which must be open, from `repo` and from the branch `name`. cm opens no other for the card,
/// so anything else stops the submit while nothing is published.
pub fn adopted(dir: &Path, repo: &Destination, number: u64, name: &str) -> Result<u64, Error> {
    let pull = read_pull(dir, repo, number)?;
    let branch = &pull.head.branch;
    match (pull.state(), pull.is_cross_repository(), branch == name) {
        (PullState::Open, false, true) => Ok(number),
        (state, cross, _) => Err(Error::Input(format!(
            "the pull request #{number} the card adopts is {state} from {branch} (from another repository: {cross}), not open from {name} in {}: cm opens no other for the card, so ask with `cm ask`",
            repo.shown
        ))),
    }
}

/// The title and body of the card's pull request, by the number it adopts or else its branch:
/// the open one, or the newest.
pub(crate) fn described(dir: &Path, target: &Target) -> Result<(String, String), Error> {
    let repo = forge_repo(dir)?;
    let pull = match target.pull {
        Some(number) => read_pull(dir, &repo, number)?,
        None => {
            let mut listed = listed(dir, &repo, &target.branch)?;
            let open = listed.iter().position(|p| p.state() == PullState::Open);
            if listed.is_empty() {
                // A failed command, so the caller reads it again.
                return Err(Error::Tool {
                    command: format!("gh api {}/pulls --method GET", repo.path()),
                    why: format!("no pull request from {}", target.branch),
                });
            }
            listed.swap_remove(open.unwrap_or_default())
        }
    };
    Ok((pull.title, pull.body.unwrap_or_default()))
}

/// Opens a pull request from `name` against the repository's default branch, which REST, unlike
/// `gh pr create`, has to be told. Its number.
fn open(dir: &Path, repo: &Destination, name: &str, title: &str, body: &str) -> Result<u64, Error> {
    let view: RepositoryView = rest(dir, repo, Class::Local, ("GET", ""), &[], None)?;
    let asked = serde_json::json!({
        "title": title,
        "body": body,
        "head": name,
        "base": view.default_branch,
    });
    let post = ("POST", "/pulls");
    let made: Pull = rest(dir, repo, Class::Network, post, &[], Some(&asked))?;
    Ok(made.number)
}

/// After the push: the existing pull request or one opened now, accepted from one
/// read of it alone, which must say it is open, from `repo` and at `head`, the commit cm
/// pushed. The forge may take a moment to move a pull request's head after a push, so that
/// read is made again for a few seconds before cm says the head is another. Refresh an
/// existing pull request only on that accepted read. An edit failure leaves it usable.
pub fn opened(
    dir: &Path,
    repo: &Destination,
    name: &str,
    head: &Oid,
    proposed: Option<u64>,
    title: &str,
    body: &str,
) -> Result<String, Error> {
    let number = match proposed {
        Some(number) => number,
        None => open(dir, repo, name, title, body)?,
    };
    let mut seen = String::new();
    for _ in 0..10 {
        let pull = read_pull(dir, repo, number)?;
        let url = &pull.html_url;
        let at = pull.head.sha == head.as_str();
        match (pull.state(), pull.is_cross_repository(), at) {
            (PullState::Open, false, true) => {
                if proposed.is_some() && (pull.title != title || pull.body() != body) {
                    let path = format!("/pulls/{number}");
                    let asked = serde_json::json!({ "title": title, "body": body });
                    let edited: Result<Pull, Error> = rest(
                        dir,
                        repo,
                        Class::Network,
                        ("PATCH", &path),
                        &[],
                        Some(&asked),
                    );
                    if let Err(error) = edited {
                        eprintln!("cm: could not update {url}: {error}");
                    }
                }
                return Ok(pull.html_url);
            }
            (PullState::Open, false, false) => {
                seen = format!(
                    "the pull request {url} for {name} is at {}, not at the pushed {head}",
                    pull.head.sha
                );
            }
            (PullState::Open, true, _) => {
                return Err(Error::Input(format!(
                    "the pull request {url} for {name} is from another repository than {}",
                    repo.shown
                )));
            }
            (PullState::Merged, _, _) => {
                return Err(Error::Input(format!(
                    "the pull request {url} for {name} is merged: if the work is already merged, submit with --commit"
                )));
            }
            (state @ PullState::Closed, _, _) => {
                return Err(Error::Input(format!(
                    "the pull request {url} for {name} is {state}, not open"
                )));
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    Err(Error::Input(seen))
}

#[cfg(test)]
mod tests {
    use super::{
        ClaimFile, NewClone, commit_all, host_of, idle, patch_id, repository_of, uncredentialed,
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

    #[test]
    fn a_remote_names_its_repository_in_every_form() {
        for url in [
            "https://github.com/o/r.git",
            "https://github.com/o/r",
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r/",
            "/tmp/forge/o/r.git",
        ] {
            assert_eq!(repository_of(url), "o/r", "{url}");
        }
    }

    #[test]
    fn a_remote_names_its_host_in_every_form() {
        for (url, host) in [
            ("https://github.com/o/r.git", "github.com"),
            ("https://www.GitHub.com/o/r", "github.com"),
            (
                "https://user:token@ghe.example.invalid:8443/o/r",
                "ghe.example.invalid",
            ),
            (
                "ssh://git@ghe.example.invalid:2222/o/r.git",
                "ghe.example.invalid",
            ),
            ("git@ghe.example.invalid:o/r.git", "ghe.example.invalid"),
            ("ghe.example.invalid:o/r", "ghe.example.invalid"),
            ("file:///tmp/o/r.git", "localhost"),
            ("/tmp/forge/o:p/r.git", "localhost"),
            ("../o/r.git", "localhost"),
        ] {
            assert_eq!(host_of(url), host, "{url}");
        }
    }

    #[test]
    fn a_failed_clone_clears_only_the_folder_it_created() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("trees/launch");
        let own = NewClone::create(&dir).unwrap().unwrap();
        assert!(NewClone::create(&dir).unwrap().is_none(), "was there");
        std::fs::create_dir_all(dir.join(".git/objects")).unwrap();
        std::fs::write(dir.join("left"), "").unwrap();
        std::os::unix::fs::symlink(root.path(), dir.join("link")).unwrap();
        own.clear().unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::rename(&dir, root.path().join("moved")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("other"), "kept").unwrap();
        assert!(own.clear().is_err());
        assert!(!own.holds_clone());
        assert!(dir.join("other").exists());
        // Git leaves nothing after most failures. The folder cm made for it goes too.
        let dir = root.path().join("trees/next");
        assert!(!NewClone::create(&dir).unwrap().unwrap().holds_clone());
        assert!(!dir.exists());
        let own = NewClone::create(&dir).unwrap().unwrap();
        std::fs::create_dir(dir.join(".git")).unwrap();
        assert!(own.holds_clone());
        assert!(dir.join(".git").exists());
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

    #[test]
    fn a_check_claim_is_refused_before_any_worktree_is_made() {
        let (_dir, work) = repository();
        let mut file = claim_file(&work);
        file.card_kind = crate::api::types::CardKind::Check;
        let empty = tempfile::tempdir().unwrap();
        let refused = super::check_out(empty.path(), &file, true, false, None, &[]).unwrap_err();
        assert!(
            matches!(&refused, crate::error::Error::Input(why)
                if why.contains("the ship script does")),
            "{refused}"
        );
        assert_eq!(std::fs::read_dir(empty.path()).unwrap().count(), 0);
    }

    fn claim_file(work: &std::path::Path) -> ClaimFile {
        let file = ClaimFile {
            epoch: "demo".parse().unwrap(),
            lane: "review".parse().unwrap(),
            launch: "launch-1".parse().unwrap(),
            reap: Vec::new(),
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
        };
        std::fs::create_dir_all(work.join(".cm")).unwrap();
        std::fs::write(
            work.join(".cm/claim.json"),
            serde_json::to_string(&file).unwrap(),
        )
        .unwrap();
        file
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
