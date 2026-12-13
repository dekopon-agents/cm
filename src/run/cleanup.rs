//! A setup result can precede hours of work. Only a loop worker with a locked
//! log can hand its build directory back, and the lock must then be released.

use std::fs::{File, Metadata, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, unlinkat};
use serde::{Deserialize, Serialize};

use super::{history, setup::log_path};
use crate::api::types::{ReceiptClaimedCard, StateView, StateWord};
use crate::error::Error;
use crate::id::{Id, same};
use crate::spawn::Spec;
use crate::worktree::{self, ClaimFile};
use crate::{git, setup};

const LOCKED_LOG: &str = "CM_RUN_LOCKED_LOG";

fn identity(meta: &Metadata) -> String {
    format!("{}:{}", meta.dev(), meta.ino())
}

pub(super) fn track(command: &mut Spec, log: &File, launch: &Id) {
    command.env_remove(LOCKED_LOG);
    match log
        .try_lock()
        .and_then(|()| log.metadata().map_err(TryLockError::Error))
    {
        Ok(meta) => {
            command.env(LOCKED_LOG, identity(&meta));
        }
        Err(error) => tracing::info!("cm run: cannot track setup worker {launch}: {error}"),
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Owner {
    service: String,
    log: String,
    clone: String,
    git: String,
    cm: String,
    claim: String,
}

fn directory(path: &Path) -> Result<String, Error> {
    let meta = path.symlink_metadata().map_err(|e| Error::io(path, e))?;
    if !meta.is_dir() {
        return Err(Error::Input(format!(
            "{} is not a directory",
            path.display()
        )));
    }
    Ok(identity(&meta))
}

impl Owner {
    fn read(dir: &Path, log: String, claim: &ClaimFile) -> Result<Self, Error> {
        let bytes = serde_json::to_vec(claim).map_err(|e| Error::Input(e.to_string()))?;
        Ok(Self {
            service: git::sha256(crate::api::base()?.as_bytes()),
            log,
            clone: directory(dir)?,
            git: directory(&dir.join(".git"))?,
            cm: directory(&dir.join(".cm"))?,
            claim: git::sha256(&bytes),
        })
    }
}

pub(crate) struct Build {
    path: PathBuf,
    owner: Owner,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Finished {
    owner: Owner,
    target: Target,
}

// An old record survives deletion. The filesystem can reuse the inode
// for a later manual build in the same clone.
#[derive(Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Target {
    device: u64,
    inode: u64,
    created: std::time::SystemTime,
}

impl Target {
    fn read(meta: &Metadata) -> io::Result<Self> {
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            created: meta.created()?,
        })
    }
}

pub(super) fn target(dir: &Path) -> Result<Option<Target>, Error> {
    let path = dir.join("target");
    match path.symlink_metadata() {
        Ok(meta) if meta.is_dir() => Target::read(&meta)
            .map(Some)
            .map_err(|e| Error::io(&path, e)),
        Ok(_) => Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(&path, e)),
    }
}

impl Build {
    pub(crate) fn capture(dir: &Path, file: &ClaimFile, status: Option<&Path>) -> Option<Self> {
        let path = status?.with_file_name(format!("{}.build.json", file.launch));
        let log = std::env::var_os(LOCKED_LOG)?.to_string_lossy().into_owned();
        match Owner::read(dir, log, file) {
            Ok(owner) => Some(Self { path, owner }),
            Err(error) => {
                eprintln!("cm work: cannot identify the build: {error}");
                None
            }
        }
    }

    pub(crate) fn finished(self, dir: &Path) {
        let target = match target(dir) {
            Ok(Some(target)) => target,
            Ok(None) => return,
            Err(error) => return eprintln!("cm work: cannot identify the build: {error}"),
        };
        let record = Finished {
            owner: self.owner,
            target,
        };
        if let Err(error) = setup::write(&self.path, &record) {
            eprintln!("cm work: cannot record the finished build: {error}");
        }
    }
}

fn regular_file(path: &Path) -> Result<bool, Error> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(meta.is_file()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io(path, e)),
    }
}

pub(super) async fn clean(
    epoch: &Id,
    lineage: &str,
    dir: &Path,
    logs: &Path,
    launch: &Id,
    lane: &str,
    receipt: &ReceiptClaimedCard,
) -> Result<(), Error> {
    let path = logs.join(format!("{launch}.build.json"));
    if !regular_file(&path)? {
        return Ok(());
    }
    let Some((_, finished)) = setup::read::<Finished>(&path)? else {
        return Ok(());
    };
    let path = log_path(logs, launch);
    let log = File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(|e| Error::io(&path, e))?;
    match log.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(error)) => return Err(Error::io(&path, error)),
    }
    let meta = log.metadata().map_err(|e| Error::io(&path, e))?;
    let matches = || -> Result<bool, Error> {
        if directory(dir)? != finished.owner.clone
            || target(dir)?.as_ref() != Some(&finished.target)
            || !regular_file(&dir.join(worktree::CLAIM))?
        {
            return Ok(false);
        }
        let file = ClaimFile::held(dir, launch)?;
        Ok(file.epoch == *epoch
            && same(file.lane.as_str(), lane)
            && same(&file.card, &receipt.card)
            && file.generation == receipt.generation
            && Owner::read(dir, identity(&meta), &file)? == finished.owner)
    };
    if !matches()? {
        return Ok(());
    }
    // The board omits terminal cards. Absence alone cannot authorize a delete.
    let view = history::standing(epoch, &receipt.card).await?;
    if view.lineage != lineage
        || !same(&view.line.card, &receipt.card)
        || !matches!(
            (view.line.state, view.detail.standing),
            (
                StateWord::Shipped,
                StateView::DoneView(_) | StateView::ForcedView(_) | StateView::JudgedView(_)
            ) | (StateWord::Cancelled, StateView::CancelledView(_))
        )
    {
        return Ok(());
    }
    git::top(dir)?;
    worktree::reapable(dir, "target")?;
    worktree::no_builds(dir)?;
    if !matches()? {
        return Ok(());
    }
    remove(dir, &finished).map_err(|e| Error::io(&dir.join("target"), e))
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

// Anchor the walk at the very directories we checked. A path replaced with
// a link during cleanup must never redirect deletion into another checkout.
fn remove(dir: &Path, finished: &Finished) -> io::Result<()> {
    let root = File::from(rustix::fs::open(dir, DIRECTORY, Mode::empty())?);
    let target = File::from(openat(&root, "target", DIRECTORY, Mode::empty())?);
    let meta = target.metadata()?;
    let parent = root.metadata()?;
    if identity(&parent) != finished.owner.clone
        || Target::read(&meta)? != finished.target
        || parent.dev() != meta.dev()
    {
        return Ok(());
    }
    empty(&target, meta.dev())?;
    unlinkat(&root, "target", AtFlags::REMOVEDIR)?;
    Ok(())
}

fn empty(dir: &File, device: u64) -> io::Result<()> {
    // An ignored target can itself contain a checkout with unpushed work.
    match rustix::fs::statat(dir, ".git", AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => return Err(io::Error::other("checkout inside target")),
        Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(error.into()),
    }
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if entry.file_type() == FileType::Directory {
            let child = File::from(openat(dir, name, DIRECTORY, Mode::empty())?);
            if child.metadata()?.dev() != device {
                return Err(io::Error::other("mount inside target"));
            }
            empty(&child, device)?;
            unlinkat(dir, name, AtFlags::REMOVEDIR)?;
        } else {
            unlinkat(dir, name, AtFlags::empty())?;
        }
    }
    Ok(())
}
