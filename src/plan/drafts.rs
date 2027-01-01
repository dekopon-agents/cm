//! An operator's view of unfiled cards in the local planning checkout.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use progenitor_client::ClientInfo;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{Header, call, with};
use crate::api::{self, types::PageWord};
use crate::file_lock::FileLock;
use crate::git::{self, Oid};
use crate::{Ctx, Error, Id, card_files, line, setup, tokens};

pub(crate) const HELP: &str = "Read-only examples from the planning checkout
  cm card drafts
  cm card drafts --days 40 --settlements decisions.txt
  cm card drafts --all --settlements decisions.txt --include-settled

For each settled design, copy the id and full Git blob id, then add a reason or
successor on the same line in decisions.txt, separated by spaces. Example line in decisions.txt
  wider-table 0123456789abcdef0123456789abcdef01234567 replaced by table-layout

Leave waiting drafts out of the file. Changing any part of the Markdown file
brings its drafts back. Settlements never hide factory files. See cm board for
registration failures.";

#[derive(clap::Args)]
pub(crate) struct Args {
    /// Include paths added in the last N days. Dates are in UTC.
    #[arg(long, default_value_t = 10, conflicts_with = "all")]
    days: u32,
    /// Include all dates in local history.
    #[arg(long)]
    all: bool,
    /// Read design decisions from this file.
    #[arg(long, value_name = "FILE")]
    settlements: Option<PathBuf>,
    /// Also show settled revisions in this listing and the reason for each.
    #[arg(long, requires = "settlements")]
    include_settled: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Taken {
    lineage: String,
    after: u64,
    ids: BTreeSet<String>,
}

async fn refresh(epoch: &Id) -> Result<BTreeSet<String>, Error> {
    let read = with(epoch, "read")?;
    let dir = setup::state_dir(epoch)?.join("drafts");
    tokens::make_folder(&dir)?;
    let service = git::sha256(read.baseurl().as_bytes());
    let path = dir.join(service).with_extension("json");
    // Lock a stable sibling across the read and rename, including a lineage reset.
    let lock = path.with_extension("lock");
    let _held = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&lock)
        .and_then(FileLock::lock)
        .map_err(|e| Error::io(&lock, e))?;
    let saved = setup::read::<Taken>(&path)?.map(|(_, state)| state);
    let after = saved.as_ref().map(|s| s.after);
    let lineage = saved.as_ref().map(|s| s.lineage.as_str());
    let page = call!(read, list_events, epoch.as_str(), after, lineage, None)?;
    let bad = |why: &str| Error::BadReply {
        operation: "list_events",
        why: why.into(),
    };
    let mut state = match page.page {
        PageWord::All => Taken {
            lineage: page.lineage.clone(),
            after: 0,
            ids: BTreeSet::new(),
        },
        PageWord::After => saved
            .filter(|s| s.lineage == page.lineage)
            .ok_or_else(|| bad("events tail without a matching baseline"))?,
    };
    for entry in &page.entries {
        if entry.seq <= state.after {
            return Err(bad("event sequence did not advance"));
        }
        state.after = entry.seq;
    }
    state.ids.extend(card_files::taken(&page));
    if page.page == PageWord::All || !page.entries.is_empty() {
        setup::prepared(&dir, &state)?
            .persist(&path)
            .map_err(|e| Error::io(&path, e.error))?;
    }
    Ok(state.ids)
}

type Decisions = BTreeMap<(String, String), String>;

fn decisions(path: &Path) -> Result<Decisions, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    let mut records = Decisions::new();
    let mut errors = Vec::new();
    for (i, row) in text.lines().enumerate() {
        let row = row.trim();
        if row.is_empty() {
            continue;
        }
        let problem = |why: &str| format!("{}:{}: {why}", path.display(), i + 1);
        let (id, rest) = row.split_once(char::is_whitespace).unwrap_or((row, ""));
        let rest = rest.trim_start();
        let (blob, reason) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        let reason = reason.trim_start();
        if let Err(why) = id.parse::<Id>() {
            errors.push(problem(&why));
        }
        if let Err(why) = Oid::parse(blob) {
            errors.push(problem(&why));
        }
        if reason.is_empty() {
            errors.push(problem("give a reason or successor after the id and blob"));
        }
        if records
            .insert(
                (id.to_ascii_lowercase(), blob.to_owned()),
                reason.to_owned(),
            )
            .is_some()
        {
            errors.push(problem(&format!("duplicate settlement for {id} {blob}")));
        }
    }
    if errors.is_empty() {
        Ok(records)
    } else {
        Err(Error::Input(errors.join("\n")))
    }
}

#[derive(Serialize)]
#[serde(tag = "source", rename_all = "lowercase")]
enum Source {
    Design,
    Factory,
    Settled { reason: String },
}

#[derive(Serialize)]
struct Draft {
    #[serde(flatten)]
    source: Source,
    id: String,
    blob: String,
    path: String,
    added: String,
    repo: Option<String>,
    requester: Option<String>,
}

impl Args {
    pub(crate) async fn run(self, ctx: &Ctx) -> Result<(), Error> {
        let epoch = ctx.epoch()?;
        let decisions = self
            .settlements
            .as_deref()
            .map(decisions)
            .transpose()?
            .unwrap_or_default();
        let (root, _) = git::folder(Path::new("."))?;
        let head = git::head(&root)?;
        if git::git(&root, &["rev-parse", "--is-shallow-repository"])? == "true" {
            eprintln!(
                "cm: shallow checkout limits history. Dates may be too recent. Use a full checkout for original dates."
            );
        }
        let prefix = card_files::prefix(epoch);
        let dates = additions(&root, &head, &prefix, (!self.all).then_some(self.days))?;
        let tree = git::offline(
            &root,
            &[
                "ls-tree",
                "-rz",
                head.as_str(),
                "--",
                "store/designs/",
                &prefix,
            ],
            None,
        )?;
        let mut listing = Listing {
            epoch,
            excluded: refresh(epoch).await?,
            decisions,
            include_settled: self.include_settled,
            rows: Vec::new(),
        };
        let mut files = Vec::new();
        for (path, blob) in git::regular_entries(&tree) {
            let Some(&added) = dates.get(path) else {
                continue;
            };
            let kind = if let Some(file) = path.strip_prefix(&prefix) {
                let Some(id) = file.strip_suffix(".md").filter(|id| !id.contains('/')) else {
                    continue;
                };
                // Factory names take precedence even over a newer design.
                if !listing.excluded.insert(id.to_ascii_lowercase()) {
                    continue;
                }
                File::Factory(id)
            } else {
                File::Design
            };
            files.push((added, path, blob, kind));
        }
        files.sort_by_key(|file| std::cmp::Reverse(file.0));
        for batch in files.chunks(64) {
            let blobs: Vec<_> = batch.iter().map(|file| file.2).collect();
            for ((at, path, blob, kind), text) in batch.iter().zip(git::texts(&root, &blobs)?) {
                listing.read(kind, path, blob, at.date(), &text);
            }
        }
        ctx.show(&listing.rows, || plain(&listing.rows))
    }
}

enum File<'a> {
    Design,
    Factory(&'a str),
}

struct Listing<'a> {
    epoch: &'a Id,
    excluded: BTreeSet<String>,
    decisions: Decisions,
    include_settled: bool,
    rows: Vec<Draft>,
}

impl Listing<'_> {
    fn read(&mut self, file: &File<'_>, path: &str, blob: &str, added: time::Date, text: &str) {
        let mut add = |source, id: &str, repo, body| {
            self.rows.push(Draft {
                source,
                id: id.into(),
                path: path.into(),
                blob: blob.into(),
                added: added.to_string(),
                repo,
                requester: requester(body),
            })
        };
        let header = |block: &str| match Header::read(block) {
            Ok(header) => Some(header),
            Err(why) => {
                eprintln!("cm: {path}: {why}");
                None
            }
        };
        // The loop uses the filename. A bad header can itself be the reason it is still here.
        if let File::Factory(id) = file {
            add(Source::Factory, id, header(text).and_then(|h| h.repo), text);
            return;
        }
        for block in blocks(text) {
            let Some(header) = header(block) else {
                continue;
            };
            let Some(name) = header.name else { continue };
            let Some((_, id)) = name.rsplit_once('/') else {
                continue;
            };
            if !name.eq_ignore_ascii_case(&line::card_name(self.epoch, id)) {
                continue;
            }
            if let Err(why) = id.parse::<Id>() {
                eprintln!("cm: {path}: {why}");
                continue;
            }
            let key = id.to_ascii_lowercase();
            if self.excluded.contains(&key) {
                continue;
            }
            let source = match self.decisions.get(&(key, blob.to_owned())) {
                Some(reason) if self.include_settled => Source::Settled {
                    reason: reason.clone(),
                },
                Some(_) => continue,
                None => Source::Design,
            };
            add(source, id, header.repo, block);
        }
    }
}

fn additions(
    root: &Path,
    head: &Oid,
    prefix: &str,
    days: Option<u32>,
) -> Result<BTreeMap<String, OffsetDateTime>, Error> {
    let mut args = vec![
        "log",
        "--no-renames",
        "--diff-filter=A",
        "--name-only",
        "-z",
        "--format=@%ct",
    ];
    let since = days.map(|n| format!("--since-as-filter={n} days ago"));
    args.extend(since.as_deref());
    let factory = format!("{prefix}*.md");
    args.extend([head.as_str(), "--", "store/designs/*cards*.md", &factory]);
    let log = git::offline(root, &args, None)?;
    let log = std::str::from_utf8(&log).map_err(|e| Error::Input(format!("git log: {e}")))?;
    let mut dates = BTreeMap::new();
    let mut date = None;
    for field in log.split_terminator('\0') {
        if let Some(stamp) = field.strip_prefix('@') {
            let seconds = stamp
                .parse::<i64>()
                .map_err(|e| Error::Input(format!("git log date {stamp}: {e}")))?;
            date = Some(
                OffsetDateTime::from_unix_timestamp(seconds)
                    .map_err(|e| Error::Input(format!("git log date {stamp}: {e}")))?,
            );
        } else if let Some(at) = date {
            dates
                .entry(field.trim_start_matches('\n').to_owned())
                .or_insert(at);
        }
    }
    Ok(dates)
}

// Every other +++ line opens a header. Keep its body only up to the next opening.
fn blocks(text: &str) -> impl Iterator<Item = &str> {
    let mut offset = 0;
    let mut starts = text
        .split_inclusive('\n')
        .filter_map(move |line| {
            let start = offset;
            offset += line.len();
            (line.trim_end() == "+++").then_some(start)
        })
        .step_by(2)
        .peekable();
    std::iter::from_fn(move || {
        let start = starts.next()?;
        Some(&text[start..starts.peek().copied().unwrap_or(text.len())])
    })
}

fn requester(block: &str) -> Option<String> {
    block
        .lines()
        .skip(1)
        .skip_while(|line| line.trim_end() != "+++")
        .skip(1)
        .take_while(|line| line.trim_end() != "+++")
        .find_map(|line| {
            let line = line.trim_start_matches([' ', '*', '_', '-', '>']);
            let (label, rest) = line.split_once([':', '.'])?;
            let who = rest.trim_start_matches(['*', '_', ' ']).trim();
            (label
                .trim_end_matches(['*', '_'])
                .eq_ignore_ascii_case("Who wants it")
                && !who.is_empty())
            .then(|| who.to_owned())
        })
}

fn plain(rows: &[Draft]) -> String {
    if rows.is_empty() {
        return "No unfiled drafts in this date range.".into();
    }
    let mut lines = Vec::new();
    for row in rows {
        let label = match row.source {
            Source::Design => "design",
            Source::Factory => "factory (unregistered)",
            Source::Settled { .. } => "settled",
        };
        lines.push(format!(
            "{} {label}  {} {}  {}  {}",
            row.added,
            row.id,
            row.blob,
            row.repo.as_deref().unwrap_or("?"),
            row.path
        ));
        if let Some(who) = &row.requester {
            lines.push(format!("  Who wants it: {who}"));
        }
        if let Source::Settled { reason } = &row.source {
            lines.push(format!("  Reason: {reason}"));
        }
    }
    if rows.iter().any(|r| matches!(r.source, Source::Factory)) {
        lines.push("See cm board for reported registration failures.".into());
    }
    lines.join("\n")
}
