//! A finished Claude Code session's own file, read for what each model spent. No text is kept.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Deserialize;
use serde_json::Value;

use super::ClaudeCounts;
use super::stream::{At, Block, Content, Told};
use crate::spend::Counts;
use crate::{Error, Id};

pub(crate) fn project(worktree: &Path, config: &Path) -> io::Result<PathBuf> {
    // Claude names the folder after the real path of the one it runs in.
    let real = worktree.canonicalize()?;
    let mut folder = String::new();
    for c in real.to_string_lossy().chars() {
        match c {
            c if c.is_ascii_alphanumeric() => folder.push(c),
            c => folder.extend(std::iter::repeat_n('-', c.len_utf16())),
        }
    }
    // A relative config directory is Claude's, so it starts from the worktree.
    Ok(worktree.join(config).join("projects").join(folder))
}

/// The model Claude Code names on a reply it wrote itself, which no model was asked for.
pub(super) const SYNTHETIC: &str = "<synthetic>";

#[derive(Debug)]
pub enum Refusal {
    /// A subagent's file has its session's id, so its run would shut out the session's.
    Subagent {
        session: PathBuf,
    },
    NoReplies,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Subagent { session } => write!(
                f,
                "this is a subagent's file, and its session's import counts it. Give the \
                 session's file, {}, once the session has ended",
                session.display()
            ),
            Self::NoReplies => f.write_str(
                "it holds no model's reply. Give a Claude Code session's file, <session-id>.jsonl",
            ),
        }
    }
}

/// One session with its subagents.
pub(crate) struct Session {
    pub(crate) id: Id,
    /// The messages the session was given, tool results aside.
    pub(crate) turns: u64,
    /// Unix seconds of its first and last message.
    pub(crate) first: u64,
    pub(crate) last: u64,
    pub(crate) models: BTreeMap<String, Replies>,
    /// Lines that could not be read, such as one cut short by a crash.
    pub(crate) unread: u64,
}

/// What one model answered.
pub(crate) struct Replies {
    pub(crate) count: u64,
    pub(crate) usage: Counts,
    /// Unix seconds of the last.
    pub(crate) last: u64,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    Assistant {
        #[serde(flatten)]
        of: Of,
        message: Reply,
    },
    User {
        #[serde(flatten)]
        of: Of,
        message: Told,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Of {
    session_id: Id,
    timestamp: At,
    /// A subagent's.
    #[serde(default)]
    is_sidechain: bool,
    /// Written by Claude Code.
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    is_compact_summary: bool,
}

/// Claude Code writes a line per content block. Those of one reply share its id, and the last
/// has its usage as it ended.
#[derive(Deserialize)]
struct Reply {
    id: String,
    model: String,
    usage: Value,
}

struct Counted {
    model: String,
    usage: ClaudeCounts,
    at: u64,
}

#[derive(Default)]
struct Read {
    /// Whose file it is: the session of its last message, and whether its first is a subagent's.
    session: Option<Id>,
    sidechain: Option<bool>,
    turns: u64,
    times: Option<(u64, u64)>,
    /// By message id.
    replies: BTreeMap<String, Counted>,
    unread: u64,
}

impl Read {
    fn file(&mut self, path: &Path) -> Result<(), Error> {
        let file = File::open(path).map_err(|e| Error::io(path, e))?;
        for line in BufReader::new(file).split(b'\n') {
            let line = line.map_err(|e| Error::io(path, e))?;
            if line.trim_ascii().is_empty() {
                continue;
            }
            if let Err(error) = serde_json::from_slice(&line).and_then(|line| self.line(line)) {
                tracing::debug!(%error, "a transcript line left out");
                self.unread += 1;
            }
        }
        Ok(())
    }

    fn line(&mut self, line: Line) -> serde_json::Result<()> {
        let of = match line {
            Line::Assistant { of, message } => {
                if message.model != SYNTHETIC {
                    let counted = Counted {
                        model: message.model,
                        usage: serde_json::from_value(message.usage)?,
                        at: of.seconds(),
                    };
                    self.replies.insert(message.id, counted);
                }
                of
            }
            Line::User { of, message } => {
                let answers_tools = match &message.content {
                    Content::Text(_) => false,
                    Content::Blocks(blocks) => {
                        (blocks.iter()).any(|block| matches!(block, Block::ToolResult { .. }))
                    }
                };
                if !(of.is_sidechain || of.is_meta || of.is_compact_summary || answers_tools) {
                    self.turns += 1;
                }
                of
            }
            Line::Other => return Ok(()),
        };
        let at = of.seconds();
        let (first, last) = self.times.get_or_insert((at, at));
        (*first, *last) = ((*first).min(at), (*last).max(at));
        self.sidechain.get_or_insert(of.is_sidechain);
        self.session = Some(of.session_id);
        Ok(())
    }
}

impl Of {
    fn seconds(&self) -> u64 {
        (self.timestamp.0.duration_since(UNIX_EPOCH)).map_or(0, |since| since.as_secs())
    }
}

/// The session in `file`, with the subagents' files under `<session-id>/subagents` beside it.
pub(crate) fn read(file: &Path) -> Result<Session, Error> {
    let refused = |why| Error::Transcript {
        path: file.to_owned(),
        why,
    };
    let path = fs::canonicalize(file).map_err(|e| Error::io(file, e))?;
    let mut main = Read::default();
    main.file(&path)?;
    let Some(id) = main.session.take() else {
        return Err(refused(Refusal::NoReplies));
    };
    let name = format!("{id}.jsonl");
    let below = (path.ancestors())
        .find(|dir| dir.ends_with(Path::new(id.as_str()).join("subagents")))
        .and_then(|subagents| subagents.parent()?.parent());
    if below.is_some() || main.sidechain == Some(true) {
        let session = below.map_or_else(|| PathBuf::from(&name), |dir| dir.join(&name));
        return Err(refused(Refusal::Subagent { session }));
    }
    let mut files = Vec::new();
    let subagents = path.with_file_name(id.as_str()).join("subagents");
    transcripts(&subagents, &mut files).map_err(|e| Error::io(&subagents, e))?;
    files.sort();
    let mut under = Read::default();
    for file in &files {
        under.file(file)?;
    }
    // A subagent's file can repeat replies of the session's. The session's own lines stand.
    let mut replies = under.replies;
    replies.extend(main.replies);
    let mut models = BTreeMap::<String, Replies>::new();
    for reply in replies.into_values() {
        let usage = Counts::from(reply.usage);
        match models.get_mut(&reply.model) {
            Some(sum) => {
                sum.count += 1;
                sum.usage.add(&usage);
                sum.last = sum.last.max(reply.at);
            }
            None => {
                let first = Replies {
                    count: 1,
                    usage,
                    last: reply.at,
                };
                models.insert(reply.model, first);
            }
        }
    }
    let times = main.times.into_iter().chain(under.times);
    let Some((first, last)) = times.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))) else {
        return Err(refused(Refusal::NoReplies));
    };
    if models.is_empty() {
        return Err(refused(Refusal::NoReplies));
    }
    Ok(Session {
        id,
        turns: main.turns,
        first,
        last,
        models,
        unread: main.unread + under.unread,
    })
}

/// Every `.jsonl` file under `dir`, which need not be there.
pub(super) fn transcripts(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    let entries = match fs::read_dir(dir) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            transcripts(&path, files)?;
        } else if path.extension().is_some_and(|ext| ext == "jsonl") {
            files.push(path);
        }
    }
    Ok(())
}
