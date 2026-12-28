//! A study keeps the answer and its baseline. Comparisons are advisory,
//! including when an operator is about to apply a new table.

mod evidence;
mod wishes;

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::{call, registration::Resource, with};
use crate::api::{self, Client, types};
use crate::card_files::CardFiles;
use crate::git;
use crate::id::{Id, same};
use crate::{Ctx, Error};

pub(crate) use wishes::ready;

// Bound cursor and run-id storage, and the requests any one evidence
// query can make. An incomplete history cannot establish a comparison.
const MAX_PAGES: usize = 1024;

pub const HELP: &str = "Use the planning checkout's lanes.toml or give --lanes FILE to locate it.
cm study register --at HEAD studies/latency.md
cm study list
cm study show latency
cm study again latency --after faster-cache --reason 'Check the new cache'
cm study again latency --drop

List reads main and paged evidence. Again pushes to main. Without enough it creates
a card now (read and plan). With enough it saves a request for the standing loop
(read). Registration from main costs two GitHub reads and sometimes an App login.
Each filed card queues one research job. Retry with the same reason and dependencies
to recover a request. Give a new reason to request another measurement.";

#[derive(clap::Subcommand)]
pub enum Command {
    /// Register published files by their header ids (plan).
    Register {
        #[arg(long)]
        at: String,
        /// Give the id for a single file. The API checks it against the header.
        #[arg(long)]
        study: Option<Id>,
        #[arg(long, conflicts_with = "files")]
        file: Option<PathBuf>,
        #[arg(required_unless_present = "file", value_name = "FILE")]
        files: Vec<PathBuf>,
    },
    /// Aged answers first, then current ones, with pending requests (read).
    List {
        /// Locate the planning checkout by its lane table.
        #[arg(long)]
        lanes: Option<PathBuf>,
    },
    /// The saved answers, comparisons, revisions and cards (read).
    Show {
        study: Id,
        /// Locate the planning checkout by its lane table.
        #[arg(long)]
        lanes: Option<PathBuf>,
    },
    /// File a rerun or wait for the study's sample. Withdraw with --drop.
    #[command(after_help = HELP)]
    Again {
        study: Id,
        /// Locate the planning checkout by its lane table.
        #[arg(long)]
        lanes: Option<PathBuf>,
        /// Local card id. Repeat to wait for several shipments.
        #[arg(long, value_name = "CARD", conflicts_with = "drop")]
        after: Vec<Id>,
        /// Why another measurement is needed, in one line.
        #[arg(long, required_unless_present = "drop", conflicts_with = "drop")]
        reason: Option<String>,
        /// Withdraw this study’s pending request from main.
        #[arg(long)]
        drop: bool,
    },
}

pub async fn run(ctx: &Ctx, command: Command) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    match command {
        Command::Register {
            at,
            study,
            file,
            mut files,
        } => {
            files.extend(file);
            Resource::Study.register(ctx, files, study, &at).await
        }
        Command::List { lanes } => {
            let read = with(epoch, "read")?;
            let studies = call!(read, list_studies)?;
            evidence::list(ctx, &read, epoch, studies, lanes.as_deref()).await
        }
        Command::Show { study, lanes } => {
            let read = with(epoch, "read")?;
            let view = call!(read, get_study, study.as_str())?;
            if ctx.json {
                return ctx.answer(&view);
            }
            evidence::show(ctx, &read, epoch, view, lanes.as_deref()).await
        }
        Command::Again {
            study,
            after,
            reason,
            drop,
            lanes,
        } => {
            let path = table_path(ctx, lanes.as_deref())?;
            let table = path
                .canonicalize()
                .map_err(|why| Error::io(&path, why))
                .and_then(|path| crate::run::read_lanes(&path).map(|_| path))
                .map_err(|why| {
                    Error::Input(format!("{why}. Give --lanes FILE in the planning checkout"))
                })?;
            let files = CardFiles::beside(&table)?;
            check_destination(&files)?;
            if drop {
                return wishes::withdraw(ctx, &files.root, epoch, &study);
            }
            let reason = crate::reason::Reason::given(crate::reason::Flag::Reason, reason)?;
            let read = with(epoch, "read")?;
            let view = call!(read, get_study, study.as_str())?;
            wishes::request(ctx, &files, epoch, view.line, after, reason.into_text()).await
        }
    }
}

fn table_path(ctx: &Ctx, lanes: Option<&Path>) -> Result<PathBuf, Error> {
    match lanes {
        Some(path) => Ok(path.to_owned()),
        None if ctx.config()?.lanes.is_some() => ctx.config()?.lanes(),
        None => Ok(git::folder(Path::new("."))?.0.join("lanes.toml")),
    }
}

// Git can push to multiple destinations or redirect pushes away from the
// planning checkout. A wish contains the caller's reason for commissioning work.
fn check_destination(files: &CardFiles) -> Result<(), Error> {
    let fetch = git::git(&files.root, &["remote", "get-url", "origin"])?;
    let push = git::git(
        &files.root,
        &["remote", "get-url", "--push", "--all", "origin"],
    )?;
    if fetch != push || crate::run::has_inline_credentials(&fetch) {
        return Err(Error::Input(
            "use a planning origin with one shared fetch and push URL and no inline credentials"
                .into(),
        ));
    }
    Ok(())
}

fn setting(name: &str) -> Option<(&str, &str)> {
    let (lane, field) = name.strip_prefix("lane ")?.split_once(':')?;
    Some((lane.trim(), field.trim()))
}

// Recorded and proposed rows have different Rust types but the same table spelling.
fn value<'a>(rows: &'a [Value], lane: &str, field: &str) -> Option<&'a Value> {
    let row = rows.iter().find(|row| {
        row["lane"]["name"]
            .as_str()
            .is_some_and(|id| same(id, lane))
    })?;
    match field {
        "model" | "effort" => row["kit"].get(field),
        "asks" => row["lane"].get(field),
        "seats" | "capacity" => row["limits"].get("capacity"),
        "lease" | "attempts" => row["limits"].get(field),
        // A missing key on a lane with limits means unlimited. JSON indexing
        // returns null for it, distinct from a missing lane or absent limits.
        "waiting" if row["limits"].is_object() => Some(&row["limits"]["waiting"]),
        _ => None,
    }
}

/// Compare the two tables, never the older values kept with an answer.
pub(super) async fn warn(
    read: &Client,
    epoch: &Id,
    proposed: &types::LanesBody,
) -> Result<(), Error> {
    let studies = call!(read, list_studies)?;
    if studies.studies.iter().all(|s| s.newest.steers.is_empty()) {
        return Ok(());
    }
    let history = call!(read, list_tables, epoch.as_str())?;
    let current = history.tables.last().ok_or_else(|| Error::BadReply {
        operation: "list_tables",
        why: "no current table".into(),
    })?;
    fn rows<T: serde::Serialize>(rows: &[T]) -> Result<Vec<Value>, Error> {
        rows.iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|why| Error::Input(why.to_string()))
    }
    let old = rows(&current.lanes)?;
    let new = rows(&proposed.lanes)?;
    for line in studies.studies {
        for name in line.newest.steers {
            let pair = setting(&name)
                .map(|(lane, field)| (value(&old, lane, field), value(&new, lane, field)));
            match pair {
                None | Some((None, None)) => eprintln!(
                    "cm: can't compare {name} for study {}, values unavailable",
                    line.study
                ),
                Some((before, after)) if before != after => {
                    eprintln!("cm: the table changes {name} for study {}", line.study)
                }
                Some(_) => {}
            }
        }
    }
    Ok(())
}
