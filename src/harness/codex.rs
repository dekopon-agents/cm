//! Command-line defaults and the optional second source of a Codex result.

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::Error;
use crate::worktree::{RESULT, SCHEMA};

/// Only the first positional argument can be the subcommand. In particular, `exec`
/// can itself be an option value or a prompt following `--`.
fn exec(args: &[String]) -> Option<(&[String], &[String])> {
    let mut words = args.iter();
    while let Some(word) = words.next() {
        match word.as_str() {
            "exec" => return Some(args.split_at(args.len() - words.len())),
            "-" | "--" => return None,
            "-a"
            | "--ask-for-approval"
            | "-c"
            | "--config"
            | "-C"
            | "--cd"
            | "-i"
            | "--image"
            | "-m"
            | "--model"
            | "-p"
            | "--profile"
            | "-s"
            | "--sandbox"
            | "--add-dir"
            | "--enable"
            | "--disable"
            | "--effort"
            | "--env"
            | "--local-provider"
            | "--remote"
            | "--remote-auth-token-env" => {
                words.next()?;
            }
            // A switch, or an option with its value attached.
            option if option.starts_with('-') => {}
            _ => return None,
        }
    }
    None
}

/// Add defaults immediately after exec. An explicit last-message option keeps the
/// command intact and gives us a path to check after the worker exits.
pub(super) fn prepare<'a>(
    dir: &Path,
    command: &mut Command,
    args: &'a [String],
) -> Result<(&'a [String], Option<LastMessage>), Error> {
    if Path::new(command.get_program())
        .file_name()
        .is_none_or(|p| p != "codex")
    {
        return Ok((args, None));
    }
    let Some((prefix, options)) = exec(args) else {
        return Ok((args, None));
    };
    let mut schema = false;
    let mut words = options
        .iter()
        .map(String::as_str)
        .take_while(|s| *s != "--");
    while let Some(word) = words.next() {
        let path = if matches!(word, "-o" | "--output-last-message") {
            words.next()
        } else if let Some(name) = word
            .strip_prefix("-o")
            .or_else(|| word.strip_prefix("--output-last-message="))
        {
            Some(name)
        } else {
            schema |= word == "--output-schema" || word.starts_with("--output-schema=");
            continue;
        };
        let last = match path {
            Some(name) if Path::new(name) != Path::new(RESULT) => {
                LastMessage::before(dir, dir.join(name))?
            }
            _ => None,
        };
        return Ok((args, last));
    }
    command.args(prefix).args(["--output-last-message", RESULT]);
    if !schema {
        command.args(["--output-schema", SCHEMA]);
    }
    Ok((options, None))
}

pub(super) struct LastMessage {
    path: PathBuf,
    before: Option<Previous>,
}

struct Previous {
    metadata: fs::Metadata,
    // Only worktree files could be swept into the submission by git add --all.
    original: Option<Vec<u8>>,
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, Error> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io(path, e)),
    }
}

fn in_checkout(dir: &Path, path: &Path) -> Result<bool, Error> {
    let root = dir.canonicalize().map_err(|e| Error::io(dir, e))?;
    let path = path.canonicalize().map_err(|e| Error::io(path, e))?;
    Ok(path
        .strip_prefix(root)
        .is_ok_and(|p| !p.starts_with(".cm") && !p.starts_with(".git")))
}

impl LastMessage {
    fn before(dir: &Path, path: PathBuf) -> Result<Option<Self>, Error> {
        let before = match metadata(&path)? {
            None => None,
            Some(meta) if meta.is_file() => {
                let original = in_checkout(dir, &path)?
                    .then(|| fs::read(&path).map_err(|e| Error::io(&path, e)))
                    .transpose()?;
                Some(Previous {
                    metadata: meta,
                    original,
                })
            }
            // A device, pipe or symlink is not a regular output file.
            Some(_) => return Ok(None),
        };
        Ok(Some(Self { path, before }))
    }

    /// Read only a new or rewritten message. Restore the checkout even when the
    /// worker wrote its own result, so neither output becomes part of its patch.
    pub(super) fn collect(self, dir: &Path, needed: bool) -> Result<Option<Vec<u8>>, Error> {
        let Self { path, before } = self;
        let Some(after) = metadata(&path)?.filter(fs::Metadata::is_file) else {
            return Ok(None);
        };
        let stamp = |m: &fs::Metadata| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec());
        if let Some(old) = &before
            && stamp(&old.metadata) == stamp(&after)
        {
            return Ok(None);
        }
        let message = needed
            .then(|| fs::read(&path).map_err(|e| Error::io(&path, e)))
            .transpose()?;
        if in_checkout(dir, &path)? {
            match before {
                None => fs::remove_file(&path),
                Some(Previous {
                    original: Some(bytes),
                    ..
                }) => fs::write(&path, bytes),
                Some(_) => {
                    return Err(Error::Input(format!(
                        "{} moved into the checkout",
                        path.display()
                    )));
                }
            }
            .map_err(|e| Error::io(&path, e))?;
        }
        Ok(message)
    }
}
