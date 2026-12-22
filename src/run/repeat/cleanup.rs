//! Reclaim builds only after both the card and its worker have finished.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{History, Interrupt, Lane, Pass, SHIP, history};
use crate::api::types::StateView;
use crate::error::Error;
use crate::id::{Id, same};
use crate::worktree::ClaimFile;

impl Pass<'_> {
    pub(super) async fn clear_builds(
        &mut self,
        epoch: &Id,
        lineage: &str,
        claims: &history::History,
    ) {
        let Ok(config) = self.config else { return };
        for start @ (lane, launch, card) in self.history.claimed_starts(claims) {
            let Some(root) = config.runner.lane(lane).and_then(Lane::worktrees) else {
                continue;
            };
            if same(lane, SHIP) {
                continue;
            }
            if let Err(error) = clear_clone(
                self.history,
                root,
                epoch,
                lineage,
                start,
                self.interrupt,
                self.clean,
            )
            .await
            {
                tracing::info!(lane, %launch, card, "cm run: cannot clear builds: {error}");
            }
            if matches!(self.interrupt, Interrupt::Stopped) {
                break;
            }
        }
    }
}

async fn clear_clone(
    history: &History,
    root: &Path,
    epoch: &Id,
    lineage: &str,
    (lane, launch, card): (&str, &Id, &str),
    interrupt: &mut Interrupt,
    clean: &mut BTreeSet<PathBuf>,
) -> Result<(), Error> {
    let dir = root.join(launch.as_str());
    if clean.contains(&dir) || !is_dir(&dir)? {
        return Ok(());
    }
    let locks = history.lock_logs(lane, launch)?;
    if locks.is_empty() || interrupt.wait(Duration::ZERO).await {
        return Ok(());
    }
    let state = crate::setup::state_dir(epoch)?;
    let builds = builds(&dir, &state)?;
    if builds.is_empty() {
        // The worker has exited, so nothing builds here again.
        clean.insert(dir);
        return Ok(());
    }
    if interrupt.wait(Duration::ZERO).await {
        return Ok(());
    }
    // A submission or ask ends the claim but can leave the card live.
    let view = history::standing(epoch, card).await?;
    if view.lineage != lineage
        || !same(&view.line.card, card)
        || !matches!(
            view.detail.standing,
            StateView::JudgedView(_)
                | StateView::DoneView(_)
                | StateView::ForcedView(_)
                | StateView::CancelledView(_)
        )
    {
        return Ok(());
    }

    // A network read or an earlier removal may have taken some time.
    // Check the clone immediately before each deletion.
    for build in builds {
        if interrupt.wait(Duration::ZERO).await
            || !is_dir(&dir)?
            || !is_dir(&dir.join(".cm"))?
            || !metadata(&dir.join(crate::worktree::CLAIM))?.is_some_and(|m| m.is_file())
        {
            return Ok(());
        }
        let claim = ClaimFile::held(&dir, launch)?;
        if claim.epoch != *epoch || !same(claim.lane.as_str(), lane) || !same(&claim.card, card) {
            return Ok(());
        }
        build.clear(&dir, &state)?;
    }
    // What is left holds a checkout. Do not walk it again on every pass.
    clean.insert(dir);
    Ok(())
}

// Walk ordinary source directories once. At a target, switch to the bounded
// search for unpacked checkouts instead of walking through build artifacts.
fn builds(dir: &Path, state: &Path) -> Result<Vec<Build>, Error> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_owned()];
    while let Some(parent) = todo.pop() {
        for path in directories(&parent)? {
            if !path.ends_with("target") {
                todo.push(path);
                continue;
            }
            if parent == dir {
                scan_target(&path, state, &mut found, true)?;
            } else if manifest(&parent)? {
                // Avoid starting Git for empty targets on every later pass.
                let mut candidates = Vec::new();
                scan_target(&path, state, &mut candidates, true)?;
                if !candidates.is_empty() && ignored(dir, &path)? {
                    found.extend(candidates);
                }
            }
        }
    }
    Ok(found)
}

fn ignored(dir: &Path, target: &Path) -> Result<bool, Error> {
    let relative = target
        .strip_prefix(dir)
        .map_err(|e| Error::Input(e.to_string()))?;
    let name = relative
        .to_str()
        .ok_or_else(|| Error::Input(format!("{} is not UTF-8", relative.display())))?;
    crate::git::ignored(dir, name)
}

fn scan_target(
    target: &Path,
    state: &Path,
    found: &mut Vec<Build>,
    copies: bool,
) -> Result<(), Error> {
    for path in directories(target)? {
        if let Some(build) = candidate(&path, state)? {
            found.push(build);
            continue;
        }
        // A cross-compilation target or a custom target directory holds profile
        // folders, but may hold logs and source too. Take only the builds.
        let children = directories(&path)?;
        let mut profiles = Vec::new();
        for child in children.iter().filter(|child| !is_doc(child)) {
            profiles.extend(candidate(child, state)?);
        }
        if !profiles.is_empty() && !source(&path)? {
            // This doc is only looked for beside profiles, so it must go first:
            // an interrupted pass then leaves them for the next one to find.
            found.extend(candidate(&path.join("doc"), state)?);
        }
        found.extend(profiles);
        if copies {
            for copy in std::iter::once(path).chain(children) {
                let nested = copy.join("target");
                if manifest(&copy)? && is_dir(&nested)? {
                    scan_target(&nested, state, found, false)?;
                }
            }
        }
    }
    Ok(())
}

fn candidate(path: &Path, state: &Path) -> Result<Option<Build>, Error> {
    let Some(entry) = metadata(path)?.filter(fs::Metadata::is_dir) else {
        return Ok(None);
    };
    let retry = marker(state, path, &entry);
    let marked = if is_doc(path) {
        // Cargo reserves the name doc, so require rustdoc's own marker.
        is_dir(&path.join("static.files"))?
    } else {
        // Cargo 1.100 stores fingerprints per unit but still locks the profile.
        is_dir(&path.join(".fingerprint"))?
            || metadata(&path.join(".cargo-lock"))?.is_some_and(|m| m.is_file())
    };
    if !marked && metadata(&retry)?.is_none() {
        return Ok(None);
    }
    // Source unpacked over a build, or directly into one, outweighs the space.
    if source(path)? {
        return Ok(None);
    }
    for child in directories(path)? {
        if source(&child)? {
            return Ok(None);
        }
    }
    Ok(Some(Build {
        path: path.to_owned(),
        retry,
    }))
}

fn is_doc(path: &Path) -> bool {
    path.file_name()
        .is_some_and(|name| name.eq_ignore_ascii_case("doc"))
}

fn source(dir: &Path) -> Result<bool, Error> {
    // A linked worktree has a .git file instead of a folder.
    Ok(metadata(&dir.join(".git"))?.is_some() || metadata(&dir.join("Cargo.toml"))?.is_some())
}

// Cargo and rustdoc never write .git, so one at any depth is somebody's work.
// Links are not followed, and a folder that cannot be read is an error. Each
// folder is asked for .git by name, as Git does: a Mac's disk ignores case.
fn holds_checkout(dir: &Path) -> Result<bool, Error> {
    let mut todo = vec![dir.to_owned()];
    while let Some(parent) = todo.pop() {
        if metadata(&parent.join(".git"))?.is_some() {
            return Ok(true);
        }
        let io = |error| Error::io(&parent, error);
        for entry in fs::read_dir(&parent).map_err(io)? {
            let entry = entry.map_err(io)?;
            if entry.file_type().map_err(io)?.is_dir() {
                todo.push(entry.path());
            }
        }
    }
    Ok(false)
}

fn manifest(dir: &Path) -> Result<bool, Error> {
    Ok(metadata(&dir.join("Cargo.toml"))?.is_some_and(|m| m.is_file()))
}

fn is_dir(path: &Path) -> Result<bool, Error> {
    Ok(metadata(path)?.is_some_and(|m| m.is_dir()))
}

fn directories(parent: &Path) -> Result<Vec<PathBuf>, Error> {
    let io = |error| Error::io(parent, error);
    let mut dirs = Vec::new();
    for entry in fs::read_dir(parent).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.file_type().map_err(io)?.is_dir()
            && entry.file_name() != ".git"
            && entry.file_name() != ".cm"
        {
            dirs.push(entry.path());
        }
    }
    Ok(dirs)
}

struct Build {
    path: PathBuf,
    retry: PathBuf,
}

// remove_dir_all can lose the build markers first. Keep the evidence outside the
// clone, tied to this directory, and never take a deletion path from it.
fn marker(state: &Path, path: &Path, entry: &fs::Metadata) -> PathBuf {
    let key = crate::git::sha256(path.as_os_str().as_encoded_bytes());
    state.join(format!("removing-{key}-{}-{}", entry.dev(), entry.ino()))
}

impl Build {
    fn clear(&self, dir: &Path, state: &Path) -> Result<(), Error> {
        // Recheck every intermediate directory from the clone down, without
        // following a link that replaced a source or target directory.
        let mut path = dir.to_owned();
        let relative = self
            .path
            .strip_prefix(dir)
            .map_err(|e| Error::Input(e.to_string()))?;
        for part in relative {
            if !is_dir(&path)? {
                return Ok(());
            }
            path.push(part);
        }
        let Some(entry) = metadata(&path)?.filter(fs::Metadata::is_dir) else {
            return Ok(());
        };
        if marker(state, &path, &entry) != self.retry {
            return Ok(());
        }
        // Look here, not in the search: this walks the whole build, and the
        // search also runs on every pass for cards that are still live.
        if holds_checkout(&path)? {
            return Ok(());
        }
        match fs::File::create_new(&self.retry) {
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(error) => return Err(Error::io(&self.retry, error)),
        }
        fs::remove_dir_all(&path).map_err(|e| Error::io(&path, e))?;
        fs::remove_file(&self.retry).map_err(|e| Error::io(&self.retry, e))
    }
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, Error> {
    match path.symlink_metadata() {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            Ok(None)
        }
        Err(error) => Err(Error::io(path, error)),
    }
}
