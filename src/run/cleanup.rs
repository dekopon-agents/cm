//! A setup result can precede hours of work. Only a loop worker with a locked
//! log can hand its build directory back, and the lock must then be released.

use std::ffi::CStr;
use std::fs::{File, Metadata, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, unlinkat};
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
    let record = logs.join(format!("{launch}.build.json"));
    if !regular_file(&record)? {
        return Ok(());
    }
    let record = Watched::read(record)?;
    let Some((_, finished)) = setup::read::<Finished>(&record.path)? else {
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
    let log_path = Watched::read(path)?;
    if identity(&meta) != identity(&log_path.meta) {
        return Ok(());
    }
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
    let index_lock = dir.join(".git/index.lock");
    let watched = [
        record,
        log_path,
        Watched::read(dir.join(worktree::CLAIM))?,
        Watched::read(dir.join(".git/index"))?,
    ];
    let output = dir.join("target");
    let io = |e| Error::io(&output, e);
    let (root, build) = open_build(dir, &finished).map_err(io)?;
    let device = finished.target.device;

    // Find repositories and mount points before removing even the first artifact.
    walk(&build, device, &|_, _, _| Ok(())).map_err(io)?;
    worktree::no_builds(dir)?;
    git::top(dir)?;
    worktree::reapable(dir, "target")?;
    if !matches()? {
        return Ok(());
    }

    // A large build can take seconds to remove. Stop on a concurrent Git
    // writer or changed handoff, including changes during the checks above.
    let remove = |parent: &File, name: &CStr, flags| -> io::Result<()> {
        if Target::read(&output.symlink_metadata()?)? != finished.target {
            return Err(io::Error::other("target replaced during cleanup"));
        }
        for file in &watched {
            file.check()?;
        }
        if index_lock.try_exists()? {
            return Err(io::Error::other("Git index locked during cleanup"));
        }
        unlinkat(parent, name, flags)?;
        Ok(())
    };
    walk(&build, device, &remove).map_err(io)?;
    remove(&root, c"target", AtFlags::REMOVEDIR).map_err(io)
}

// Git normally renames a new index into place. Check for in-place edits too.
struct Watched {
    path: PathBuf,
    meta: Metadata,
}

impl Watched {
    fn read(path: PathBuf) -> Result<Self, Error> {
        let meta = path.symlink_metadata().map_err(|e| Error::io(&path, e))?;
        if !meta.is_file() {
            return Err(Error::Input(format!(
                "{} is not a regular file",
                path.display()
            )));
        }
        Ok(Self { path, meta })
    }

    fn check(&self) -> io::Result<()> {
        let now = self.path.symlink_metadata()?;
        let stamp = |m: &Metadata| (m.dev(), m.ino(), m.ctime(), m.ctime_nsec());
        if stamp(&now) != stamp(&self.meta) {
            return Err(io::Error::other(format!(
                "{} changed during cleanup",
                self.path.display()
            )));
        }
        Ok(())
    }
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

// Keep both directory handles through inspection and removal. A replaced
// path must not redirect either walk into another checkout.
fn open_build(dir: &Path, finished: &Finished) -> io::Result<(File, File)> {
    let root = File::from(rustix::fs::open(dir, DIRECTORY, Mode::empty())?);
    let parent = root.metadata()?;
    let build = child(&root, c"target", parent.dev())?;
    if identity(&parent) != finished.owner.clone
        || Target::read(&build.metadata()?)? != finished.target
    {
        return Err(io::Error::other("clone or target replaced before cleanup"));
    }
    Ok((root, build))
}

// Linux bind mounts can share the parent's device. Ask the kernel to
// reject the crossing at open, including for target itself. Never fall back
// to an unrestricted open if the kernel cannot enforce this.
fn child(parent: &File, name: &CStr, device: u64) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    let fd = rustix::fs::openat2(
        parent,
        name,
        DIRECTORY,
        Mode::empty(),
        rustix::fs::ResolveFlags::NO_XDEV,
    )?;
    #[cfg(not(target_os = "linux"))]
    let fd = rustix::fs::openat(parent, name, DIRECTORY, Mode::empty())?;
    let file = File::from(fd);
    if file.metadata()?.dev() != device {
        return Err(io::Error::other("mount inside target"));
    }
    Ok(file)
}

fn contains(dir: &File, name: &str) -> io::Result<bool> {
    match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(rustix::io::Errno::NOENT) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

// Walk relative to the opened directories in both passes. Never follow a
// link, and check for Git data before descending into refs or objects.
fn walk(
    dir: &File,
    device: u64,
    visit: &impl Fn(&File, &CStr, AtFlags) -> io::Result<()>,
) -> io::Result<()> {
    if contains(dir, ".git")?
        || (contains(dir, "HEAD")? && (contains(dir, "objects")? || contains(dir, "commondir")?))
    {
        return Err(io::Error::other("Git repository inside target"));
    }
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        if entry.file_type() == FileType::Directory {
            let subdir = child(dir, name, device)?;
            walk(&subdir, device, visit)?;
            visit(dir, name, AtFlags::REMOVEDIR)?;
        } else {
            visit(dir, name, AtFlags::empty())?;
        }
    }
    Ok(())
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn a_mount_is_refused_even_when_the_device_matches() {
    // Supply the mounted device itself so a device-only check would pass.
    // No privileges or changes to the mount namespace are needed.
    let root = File::open("/").unwrap();
    let device = std::fs::metadata("/proc").unwrap().dev();
    let error = child(&root, c"proc", device).unwrap_err();
    assert_eq!(error.raw_os_error(), Some(libc::EXDEV));
}
