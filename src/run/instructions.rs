//! Instruction files belong to the machine. Only the table and texts at one fetched
//! commit count, even when the checkout has edits or is on another branch.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde::Deserialize;

use super::{logging, repeat};
use crate::card_files::CardFiles;
use crate::config::Config;
use crate::git::{self, Oid};
use crate::{Ctx, Error, Id, setup};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Compare only. Name every missing or different file and exit 1 if any differ.
    #[arg(long)]
    check: bool,
    /// Lane table in the cards checkout. Read instructions.toml one folder above
    /// its directory on origin/main. Defaults to lanes in config.toml.
    #[arg(long)]
    lanes: Option<PathBuf>,
    /// Local settings with machine = "desk". Defaults to settings in config.toml.
    #[arg(long)]
    settings: Option<PathBuf>,
}

impl Args {
    pub(crate) fn run(self, ctx: &Ctx) -> Result<ExitCode, Error> {
        let settings = self.settings.map_or_else(|| ctx.config()?.settings(), Ok)?;
        let machine = repeat::read_settings(&settings)?.machine.ok_or_else(|| {
            Error::Input(format!("set machine at the top of {}", settings.display()))
        })?;
        let problems = sync(&machine, self.lanes.as_deref(), self.check, None)?;
        if ctx.json || !problems.is_empty() {
            ctx.show(&problems, || problems.join("\n"))?;
        }
        Ok(if problems.is_empty() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}

/// Remember only outstanding problems. A repair lets a later edit speak again.
#[derive(Default)]
pub(super) struct Notices {
    previous: BTreeSet<String>,
}

impl Notices {
    pub(super) fn refresh(&mut self, machine: &Id, lanes: Option<&Path>) {
        // An offline origin must not cost a start the full network timeout.
        let problems = match sync(machine, lanes, false, Some(Duration::from_secs(10))) {
            Ok(problems) => problems.into_iter().collect::<BTreeSet<_>>(),
            Err(error) => {
                logging::diagnostic!(
                    "cm: instructions: {error}. Starting with the files already here"
                );
                return;
            }
        };
        for problem in problems.difference(&self.previous) {
            logging::diagnostic!("cm: instructions: {problem}");
        }
        self.previous = problems;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Table {
    files: Vec<toml::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    source: String,
    destination: PathBuf,
    machines: Vec<Id>,
}

fn destination(path: &Path) -> Result<PathBuf, String> {
    let path = if let Ok(rest) = path.strip_prefix("~") {
        if rest.as_os_str().is_empty() {
            return Err("give a file under ~/".into());
        }
        let home = std::env::var_os("HOME").ok_or("set HOME to expand ~")?;
        PathBuf::from(home).join(rest)
    } else {
        path.to_owned()
    };
    if !path.is_absolute()
        || path.file_name().is_none()
        || path.components().any(|c| c == Component::ParentDir)
    {
        return Err("give an absolute destination or ~/file without ..".into());
    }
    Ok(path)
}

impl Table {
    fn for_machine(self, machine: &Id) -> Result<BTreeMap<PathBuf, String>, Error> {
        let mut files = BTreeMap::new();
        let mut problems = Vec::new();
        for (i, row) in self.files.into_iter().enumerate() {
            let at = format!("files[{}]", i + 1);
            let row: Row = match row.try_into() {
                Ok(row) => row,
                Err(error) => {
                    problems.push(format!("{at}: {}", error.message()));
                    continue;
                }
            };
            if row.source.split('/').any(|p| matches!(p, "" | "." | "..")) {
                problems.push(format!(
                    "{at}: name the source from the repository root without . or .."
                ));
            }
            if row.machines.is_empty() {
                problems.push(format!("{at}: list at least one machine"));
            }
            let path = match destination(&row.destination) {
                Ok(path) => path,
                Err(why) => {
                    problems.push(format!("{at}: {why}"));
                    continue;
                }
            };
            if row.machines.contains(machine) && files.insert(path.clone(), row.source).is_some() {
                problems.push(format!(
                    "{at}: give {} only once for {machine}",
                    path.display()
                ));
            }
        }
        if !problems.is_empty() {
            return Err(Error::Input(problems.join(". ")));
        }
        Ok(files)
    }
}

fn sync(
    machine: &Id,
    lanes: Option<&Path>,
    check: bool,
    fetch_limit: Option<Duration>,
) -> Result<Vec<String>, Error> {
    let lanes = lanes.map_or_else(|| Config::read()?.lanes(), |p| Ok(p.to_owned()))?;
    let cards = CardFiles::beside(&lanes)?;
    let root = &cards.root;
    let tip = if check {
        git::card_snapshot(root)?
    } else {
        git::card_tip_within(root, fetch_limit)?
    };
    let folder = Path::new(&cards.lanes).parent().and_then(Path::parent);
    let path = folder.unwrap_or(Path::new("")).join("instructions.toml");
    let path = path.to_string_lossy();
    let Some((_, bytes)) = git::regular_if_present(root, &path, tip.as_str())? else {
        return Ok(Vec::new());
    };
    let table: Table = toml::from_slice(&bytes)
        .map_err(|why| Error::Input(format!("{path}: {}", why.message())))?;
    let files = table
        .for_machine(machine)
        .map_err(|why| Error::Input(format!("{path}: {why}")))?;
    let mut problems = Vec::new();
    for (file, source) in files {
        if let Err(why) = update(root, &tip, &source, &file, check) {
            problems.push(format!("{}: {why}", file.display()));
        }
    }
    Ok(problems)
}

/// The caller names the destination in every diagnostic, including Git errors.
fn update(root: &Path, tip: &Oid, source: &str, file: &Path, check: bool) -> Result<(), String> {
    let (_, wanted) = git::regular(root, source, tip.as_str()).map_err(|e| e.to_string())?;
    match file.symlink_metadata() {
        Ok(meta) if !meta.is_file() => {
            return Err("expected a regular file, left in place".into());
        }
        Ok(_) => {
            let bytes = fs::read(file).map_err(|e| e.to_string())?;
            if bytes == wanted {
                return Ok(());
            }
            if check {
                return Err("differs from main".into());
            }
            if !git::held_bytes(root, tip, &bytes).map_err(|e| e.to_string())? {
                return Err(format!(
                    "kept local edit. Commit it to {source} on main or move it aside"
                ));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if check {
                return Err("missing".into());
            }
        }
        Err(e) => return Err(e.to_string()),
    }
    let dir = file.parent().ok_or("missing parent directory")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    setup::prepared_bytes(dir, &wanted)
        .map_err(|e| e.to_string())?
        .persist(file)
        .map_err(|e| e.error.to_string())?;
    Ok(())
}
