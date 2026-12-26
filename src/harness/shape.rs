//! What a run did, counted from what its harness already wrote: Codex's `--json` lines and
//! journal, Claude's session transcript. What can't be seen is left out with the reason.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::reads::{Counted, Reads, unwrapped};
use super::stream::At;
use super::transcript::{SYNTHETIC, transcripts};
use crate::telemetry::Span;

/// Why a part of a run's shape is left out.
#[derive(Debug)]
pub(super) enum Unseen {
    /// Neither Codex nor Claude ran, as far as cm can tell.
    Harness,
    /// Codex ran without `--json`.
    Events,
    Thread,
    Journal,
    JournalUnread(io::Error),
    /// The journal counts a turn that was not this run's, or may not have been.
    OtherTurn,
    Totals,
    Worktree(io::Error),
    ConfigDir,
    Session,
    SessionName,
    Transcript,
    Transcripts(usize),
    TranscriptUnread(io::Error),
    /// Neither Codex's events nor Claude's list of refused calls were printed.
    Refusals,
    /// The run ended before a read did, or its output was not recorded.
    Output,
}

impl fmt::Display for Unseen {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Harness => f.write_str("cm can't tell which harness the command ran"),
            Self::Events => f.write_str("the command printed no Codex events"),
            Self::Thread => f.write_str("Codex named no single thread"),
            Self::Journal => f.write_str("no one journal shows the turn of this Codex thread"),
            Self::JournalUnread(error) => write!(f, "the Codex journal could not be read: {error}"),
            Self::OtherTurn => f.write_str("the Codex journal holds another turn"),
            Self::Totals => f.write_str("the Codex journal holds no token totals"),
            Self::Worktree(error) => write!(f, "the worktree could not be resolved: {error}"),
            Self::ConfigDir => f.write_str("no Claude config directory is known"),
            Self::Session => {
                f.write_str("Claude named no session, and none was written during the run")
            }
            Self::SessionName => f.write_str("the session Claude named is no file name"),
            Self::Transcript => f.write_str("the Claude session has no transcript"),
            Self::Transcripts(count) => write!(
                f,
                "Claude named no session, and its folder has {count} transcripts"
            ),
            Self::TranscriptUnread(error) => {
                write!(f, "the Claude transcript could not be read: {error}")
            }
            Self::Refusals => f.write_str("the command printed no word of what was refused"),
            Self::Output => f.write_str("a read has no recorded output"),
        }
    }
}

/// How long the harness took and what it was handed, which cm sees for any command.
#[derive(Clone, Copy, Serialize)]
pub(super) struct Handed {
    pub(super) wall_ms: u64,
    #[serde(flatten)]
    pub(super) sent: Option<Sent>,
}

/// What cm wrote to the harness's standard input.
#[derive(Clone, Copy, Serialize)]
pub(super) struct Sent {
    pub(super) packet_bytes: usize,
    /// What cm sent after the packet.
    pub(super) added_bytes: usize,
}

/// The keys are the API's `shape` and, under `cm.shape.`, the worker span's.
#[derive(Serialize)]
pub(super) struct Shape {
    #[serde(flatten)]
    handed: Handed,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_calls: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_calls: Option<BTreeMap<String, u64>>,
    #[serde(flatten)]
    reads: Option<Counted>,
    /// The calls the harness's judge refused.
    #[serde(skip_serializing_if = "Option::is_none")]
    refused: Option<u64>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    left_out: BTreeMap<&'static str, String>,
}

type Tools = (BTreeMap<String, u64>, Counted);

impl Shape {
    pub(super) fn new(
        handed: Handed,
        model_calls: Result<u64, Unseen>,
        tools: Result<Tools, Unseen>,
        refused: Result<u64, Unseen>,
    ) -> Self {
        let mut left_out = BTreeMap::new();
        let model_calls = model_calls
            .map_err(|why| left_out.insert("model_calls", why.to_string()))
            .ok();
        let (tool_calls, reads) = tools
            .map_err(|why| {
                left_out.insert("tool_calls", why.to_string());
                left_out.insert("reads", why.to_string());
            })
            .ok()
            .unzip();
        for key in reads.iter().flat_map(Counted::unmeasured) {
            left_out.insert(key, Unseen::Output.to_string());
        }
        let refused = refused
            .map_err(|why| left_out.insert("refused", why.to_string()))
            .ok();
        Self {
            handed,
            model_calls,
            tool_calls,
            reads,
            refused,
            left_out,
        }
    }

    /// Everything one source would have shown is left out for the one reason. What was refused
    /// is in what the command printed.
    pub(super) fn unseen(handed: Handed, why: &Unseen, refused: Result<u64, Unseen>) -> Self {
        let left_out = ["model_calls", "tool_calls", "reads"].map(|key| (key, why.to_string()));
        let mut left_out = BTreeMap::from(left_out);
        let refused = refused
            .map_err(|why| left_out.insert("refused", why.to_string()))
            .ok();
        Self {
            handed,
            model_calls: None,
            tool_calls: None,
            reads: None,
            refused,
            left_out,
        }
    }

    /// The shape as the spend line keeps it. Its counts go on `trace`, the paths don't.
    pub(super) fn traced(&self, trace: &Span) -> serde_json::Result<Map<String, Value>> {
        let shape = serde_json::to_value(self)?;
        for (key, value) in shape.as_object().into_iter().flatten() {
            if let Some(count) = value.as_u64() {
                trace.count(format!("cm.shape.{key}"), count);
            }
        }
        for (name, count) in self.tool_calls.iter().flatten() {
            trace.count(format!("cm.shape.tool_calls.{name}"), *count);
        }
        serde_json::from_value(shape)
    }
}

/// The items Codex printed, by id: each is printed when it starts and again when it ends.
#[derive(Default)]
pub(super) struct Items {
    seen: bool,
    items: BTreeMap<String, Item>,
    /// The newest message of a turn that has not completed.
    message: Option<String>,
    /// The last message of the newest completed turn that had one.
    pub(super) answer: Option<String>,
}

struct Item {
    kind: String,
    command: Option<String>,
    /// The size of its output, once it has ended.
    output: Option<u64>,
}

impl Items {
    pub(super) fn read(&mut self, line: &[u8]) {
        #[derive(Deserialize)]
        struct Line {
            r#type: String,
            item: Option<Printed>,
        }
        #[derive(Deserialize)]
        struct Printed {
            id: String,
            r#type: String,
            command: Option<String>,
            aggregated_output: Option<String>,
            text: Option<String>,
        }
        let Ok(text) = std::str::from_utf8(line) else {
            return;
        };
        // Any other line is the other harness's, or no event.
        let Ok(line) = super::whole::<Line>(text) else {
            return;
        };
        match (line.r#type.as_str(), line.item) {
            ("thread.started", _) => self.seen = true,
            ("turn.completed", _) => self.answer = self.message.take().or(self.answer.take()),
            (event @ ("item.started" | "item.updated" | "item.completed"), Some(item)) => {
                self.seen = true;
                if event == "item.completed" && item.r#type == "agent_message" {
                    self.message = item.text;
                }
                let output = item.aggregated_output.map(|text| text.len() as u64);
                let id = item.id;
                let item = Item {
                    kind: item.r#type,
                    command: item.command,
                    output: output.filter(|_| event == "item.completed"),
                };
                self.items.insert(id, item);
            }
            _ => {}
        }
    }

    pub(super) fn tools(self, worktree: &Path) -> Result<Tools, Unseen> {
        if !self.seen {
            return Err(Unseen::Events);
        }
        let mut reads = Reads::codex(worktree).map_err(Unseen::Worktree)?;
        let mut tools = BTreeMap::new();
        for item in self.items.into_values() {
            // The rest are calls. A to-do list is one item however often it is written.
            if matches!(
                item.kind.as_str(),
                "agent_message" | "reasoning" | "error" | "todo_list"
            ) {
                continue;
            }
            if let Some(command) = item.command {
                let command = unwrapped(&command).unwrap_or(command);
                reads.command(&command, None, item.output);
            }
            *tools.entry(item.kind).or_default() += 1;
        }
        Ok((tools, reads.counted()))
    }
}

/// Where a Claude run's transcript is looked for.
pub(super) struct Session<'a> {
    pub(super) worktree: &'a Path,
    /// The login's config directory. None is the one Claude inherits from cm.
    pub(super) profile: Option<&'a Path>,
    pub(super) id: Option<&'a str>,
    pub(super) started: SystemTime,
}

struct Call {
    name: String,
    cwd: Option<String>,
    /// A `Read`'s file or a `Bash`'s command.
    input: Option<String>,
}

impl Session<'_> {
    /// Replies and calls, each counted once by its id: a reply is written a block at a time,
    /// and a subagent's file can repeat what the session's own holds.
    pub(super) fn read(&self) -> Result<(u64, Tools), Unseen> {
        let mut reads = Reads::claude(self.worktree).map_err(Unseen::Worktree)?;
        let mut replies = BTreeSet::new();
        let mut calls = BTreeMap::new();
        let mut outputs = BTreeMap::new();
        for path in self.transcripts()? {
            lines(&path, |line| {
                // A resumed session's file holds its earlier runs. The times are in whole
                // milliseconds.
                let at = line["timestamp"].as_str().map(str::to_owned);
                if at
                    .and_then(|at| At::try_from(at).ok())
                    .is_some_and(|at| at.0 + Duration::from_millis(1) < self.started)
                {
                    return;
                }
                let message = &line["message"];
                let blocks = message["content"].as_array().into_iter().flatten();
                match line["type"].as_str() {
                    Some("assistant") => {
                        if message["model"] != SYNTHETIC
                            && let Some(id) = message["id"].as_str()
                        {
                            replies.insert(id.to_owned());
                        }
                        for block in blocks.filter(|block| block["type"] == "tool_use") {
                            let (Some(id), Some(name)) =
                                (block["id"].as_str(), block["name"].as_str())
                            else {
                                continue;
                            };
                            let input = match name {
                                "Read" => &block["input"]["file_path"],
                                "Bash" => &block["input"]["command"],
                                _ => &Value::Null,
                            };
                            calls.entry(id.to_owned()).or_insert_with(|| Call {
                                name: name.to_owned(),
                                cwd: line["cwd"].as_str().map(str::to_owned),
                                input: input.as_str().map(str::to_owned),
                            });
                        }
                    }
                    Some("user") => {
                        for block in blocks.filter(|block| block["type"] == "tool_result") {
                            if let Some(id) = block["tool_use_id"].as_str() {
                                outputs.insert(id.to_owned(), bytes(&block["content"]));
                            }
                        }
                    }
                    _ => {}
                }
            })
            .map_err(Unseen::TranscriptUnread)?;
        }
        let mut tools = BTreeMap::new();
        for (id, call) in calls {
            let output = outputs.get(&id).copied();
            let (input, cwd) = (call.input.as_deref(), call.cwd.as_deref());
            match (call.name.as_str(), input) {
                ("Read", path) => reads.call(path, cwd, output),
                ("Bash", Some(command)) => reads.command(command, cwd, output),
                _ => {}
            }
            *tools.entry(call.name).or_default() += 1;
        }
        Ok((replies.len() as u64, (tools, reads.counted())))
    }

    /// The session's transcript and its subagents'.
    fn transcripts(&self) -> Result<Vec<PathBuf>, Unseen> {
        let config = match self.profile {
            Some(profile) => profile.to_owned(),
            None => std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                .or_else(|| std::env::home_dir().map(|home| home.join(".claude")))
                .ok_or(Unseen::ConfigDir)?,
        };
        // Claude names the folder after the real path of the one it runs in.
        let real = self.worktree.canonicalize().map_err(Unseen::Worktree)?;
        let mut folder = String::new();
        for c in real.to_string_lossy().chars() {
            match c {
                c if c.is_ascii_alphanumeric() => folder.push(c),
                c => folder.extend(std::iter::repeat_n('-', c.len_utf16())),
            }
        }
        // A relative config directory is Claude's, so it starts from the worktree.
        let folder = self.worktree.join(config).join("projects").join(folder);
        let session = match self.id {
            Some(id) if id.contains('/') => return Err(Unseen::SessionName),
            Some(id) => folder.join(format!("{id}.jsonl")),
            None => self.only(&folder)?,
        };
        if !session.try_exists().map_err(Unseen::TranscriptUnread)? {
            return Err(Unseen::Transcript);
        }
        let mut all = vec![session.clone()];
        transcripts(&session.with_extension("").join("subagents"), &mut all)
            .map_err(Unseen::TranscriptUnread)?;
        Ok(all)
    }

    /// A run that was cut printed no session. The worktree's one transcript is its own, unless
    /// an earlier launch in the same worktree wrote it.
    fn only(&self, folder: &Path) -> Result<PathBuf, Unseen> {
        let all = jsonl(folder).map_err(Unseen::TranscriptUnread)?;
        let [path] = all.as_slice() else {
            return Err(match all.len() {
                0 => Unseen::Session,
                count => Unseen::Transcripts(count),
            });
        };
        let written = fs::metadata(path)
            .and_then(|file| file.modified())
            .map_err(Unseen::TranscriptUnread)?;
        // A file's clock can run a few milliseconds behind.
        if written + Duration::from_secs(1) < self.started {
            return Err(Unseen::Session);
        }
        Ok(path.clone())
    }
}

/// The `.jsonl` files directly in `dir`, or none without that folder.
fn jsonl(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "jsonl") {
            files.push(path);
        }
    }
    Ok(files)
}

/// Every whole line of `path`. A run that was killed can leave its last one unfinished.
fn lines(path: &Path, mut visit: impl FnMut(&Value)) -> io::Result<()> {
    let mut input = BufReader::new(File::open(path)?);
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut input)
            .take(super::LINE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read > super::LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized line"));
        }
        if !line.ends_with(b"\n") {
            return Ok(());
        }
        visit(&serde_json::from_slice(&line)?);
    }
}

/// The text of a tool's result, which is a string or a list of blocks.
fn bytes(content: &Value) -> u64 {
    let blocks = content.as_array().into_iter().flatten();
    let texts = blocks.filter_map(|block| block["text"].as_str());
    content
        .as_str()
        .into_iter()
        .chain(texts)
        .map(|text| text.len() as u64)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worktree reached through a link, and the folder Claude keeps its sessions in.
    struct Scene {
        dir: tempfile::TempDir,
        folder: PathBuf,
    }

    impl Scene {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let real = dir.path().canonicalize().unwrap().join("a_tree.d");
            fs::create_dir(&real).unwrap();
            fs::write(real.join("file"), "text").unwrap();
            std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
            let name = real.to_str().unwrap().replace(['/', '_', '.'], "-");
            let folder = dir.path().join("config/projects").join(name);
            fs::create_dir_all(&folder).unwrap();
            Self { dir, folder }
        }

        fn write(&self, name: &str, text: &str) {
            fs::write(self.folder.join(name), text).unwrap();
        }

        fn read(&self, id: Option<&str>, started: SystemTime) -> Result<(u64, Tools), Unseen> {
            Session {
                worktree: &self.dir.path().join("link"),
                profile: Some(&self.dir.path().join("config")),
                id,
                started,
            }
            .read()
        }
    }

    fn reply(id: &str) -> String {
        let read = serde_json::json!({"type":"tool_use","id":format!("call-{id}"),"name":"Bash",
            "input":{"command":"cat file"}});
        let message = serde_json::json!({"id":id,"model":"model-a","content":[read]});
        format!(
            "{}\n",
            serde_json::json!({"type":"assistant","message":message})
        )
    }

    #[test]
    fn a_linked_worktrees_session_is_found_and_its_unfinished_line_passed_over() {
        let scene = Scene::new();
        scene.write("one.jsonl", &format!("{}{{\"type\":", reply("a")));
        let (replies, (tools, reads)) = scene.read(Some("one"), SystemTime::now()).unwrap();
        assert_eq!((replies, tools["Bash"]), (1, 1));
        let reads = serde_json::to_value(reads).unwrap();
        assert_eq!(reads["read_paths"], serde_json::json!(["file"]));
    }

    #[test]
    fn without_a_session_only_the_runs_own_transcript_is_taken() {
        let scene = Scene::new();
        let now = SystemTime::now();
        assert!(matches!(scene.read(None, now), Err(Unseen::Session)));
        // A subagent's file is in a folder of its own, and is no second session.
        fs::create_dir_all(scene.folder.join("one/subagents")).unwrap();
        scene.write("one/subagents/agent-1.jsonl", &reply("b"));
        scene.write("one.jsonl", &reply("a"));
        assert_eq!(scene.read(None, now).unwrap().0, 2);
        // An earlier launch in the same worktree left it.
        let later = now + Duration::from_secs(60);
        assert!(matches!(scene.read(None, later), Err(Unseen::Session)));
        scene.write("two.jsonl", &reply("c"));
        assert!(matches!(scene.read(None, now), Err(Unseen::Transcripts(2))));
        assert_eq!(scene.read(Some("two"), now).unwrap().0, 1);
        assert!(matches!(
            scene.read(Some("../two"), now),
            Err(Unseen::SessionName)
        ));
    }
}
