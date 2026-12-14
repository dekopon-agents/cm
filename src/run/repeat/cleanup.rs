//! Reclaim builds only after both the card and its worker have finished.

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
            if let Err(error) =
                clear_clone(self.history, root, epoch, lineage, start, self.interrupt).await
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
) -> Result<(), Error> {
    let dir = root.join(launch.as_str());
    if !is_dir(&dir)? {
        return Ok(());
    }
    let state = crate::setup::state_dir(epoch)?;
    let builds = builds(&dir, &state)?;
    if builds.is_empty() {
        return Ok(());
    }
    let locks = history.lock_logs(lane, launch)?;
    if locks.is_empty() || interrupt.wait(Duration::ZERO).await {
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
            break;
        }
        let claim = ClaimFile::held(&dir, launch)?;
        if claim.epoch != *epoch || !same(claim.lane.as_str(), lane) || !same(&claim.card, card) {
            break;
        }
        build.clear(&dir, &state)?;
    }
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
    'build: for path in directories(target)? {
        let Some(entry) = metadata(&path)?.filter(fs::Metadata::is_dir) else {
            continue;
        };
        let retry = marker(state, &path, &entry);
        if path.ends_with("doc")
            || is_dir(&path.join(".fingerprint"))?
            || metadata(&retry)?.is_some_and(|m| m.is_file())
        {
            found.push(Build { path, retry });
            continue;
        }
        let children = directories(&path)?;
        for child in &children {
            if is_dir(&child.join(".fingerprint"))? {
                // A cross-compilation target contains the profile directories.
                found.push(Build { path, retry });
                continue 'build;
            }
        }
        if copies {
            for source in std::iter::once(path).chain(children) {
                let nested = source.join("target");
                if manifest(&source)? && is_dir(&nested)? {
                    scan_target(&nested, state, found, false)?;
                }
            }
        }
    }
    Ok(())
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

// remove_dir_all can lose .fingerprint first. Keep the evidence outside the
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
