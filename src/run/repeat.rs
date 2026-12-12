//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::signal::unix::{Signal, SignalKind, signal};
use toml::Spanned;
use toml::de::{DeTable, DeValue, Deserializer};

use super::gauge::{Account, Gate, PushThrough, StartPhase, TimeError, Timestamp};
use super::{Mode, wanted};
use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::tokens;

enum Interrupt {
    Listening(Signal),
    Stopped,
}

impl Interrupt {
    async fn wait(&mut self, duration: Duration) -> bool {
        let Self::Listening(signal) = self else {
            return true;
        };
        tokio::select! {
            biased;
            _ = signal.recv() => {
                *self = Self::Stopped;
                true
            },
            _ = tokio::time::sleep(duration) => false,
        }
    }
}

pub(super) async fn run(
    ctx: &Ctx,
    epoch: &Id,
    every: u64,
    key: &Path,
    lanes: &Path,
    settings: &Path,
) -> Result<(), Error> {
    let signal = signal(SignalKind::interrupt())
        .map_err(|e| Error::Input(format!("cannot listen for SIGINT: {e}")))?;
    let mut interrupt = Interrupt::Listening(signal);
    let every = Duration::from_secs(every);
    while !interrupt.wait(Duration::ZERO).await {
        let began = Instant::now();
        if let Err(error) =
            tokens::read_key(key).and_then(|key| tokens::renew(&key, epoch, 6 * 3600))
        {
            eprintln!("cm run: renewal: {error}");
        }
        if interrupt.wait(Duration::ZERO).await {
            break;
        }
        let table = read_lanes(lanes)
            .map_err(|error| eprintln!("cm run: lanes: {error}"))
            .ok();
        let config = match read_settings(settings, table.as_ref()) {
            Ok((runner, entries)) => table.map(|table| Config {
                table,
                runner,
                entries,
            }),
            Err(error) => {
                eprintln!("cm run: settings: {error}");
                None
            }
        };
        if interrupt.wait(Duration::ZERO).await {
            break;
        }
        let pass = Pass {
            config,
            interrupt: &mut interrupt,
        };
        super::pass(ctx, epoch, Mode::Loop(pass)).await?;
        if interrupt.wait(every.saturating_sub(began.elapsed())).await {
            break;
        }
    }
    Ok(())
}

pub(super) struct Pass<'a> {
    config: Option<Config>,
    interrupt: &'a mut Interrupt,
}

struct Config {
    table: crate::lanes::Lanes,
    runner: Settings,
    entries: Entries,
}

struct PlannedLane<'a> {
    name: &'a str,
    cards: &'a [String],
    ready: Ready<'a>,
}

impl Pass<'_> {
    pub(super) async fn interrupted(&mut self) -> bool {
        // Give the reactor a turn to deliver signals after synchronous Git and file
        // operations, even when the next API call would otherwise start immediately.
        self.interrupt.wait(Duration::ZERO).await
    }

    pub(super) async fn starts(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &[types::LaneDemand],
        events: Option<&[types::Logged]>,
        now: u64,
    ) {
        let Some(config) = &self.config else {
            return;
        };
        let mut planned = Vec::new();
        for row in lanes {
            let Some(cards) = wanted(row, events, now).filter(|cards| !cards.is_empty()) else {
                continue;
            };
            if self.interrupt.wait(Duration::ZERO).await {
                return;
            }
            let lane = row.lane.as_str();
            let ready = match Ready::lane(&config.table, &config.runner, lane) {
                Ok(ready) => ready,
                Err(error) => {
                    eprintln!("cm run: starts: {lane}: {error}");
                    continue;
                }
            };
            if config.entries.held.contains(&ready.account().to_string()) {
                continue;
            }
            planned.push(PlannedLane {
                name: lane,
                cards,
                ready,
            });
        }

        let mut gauges = BTreeMap::new();
        for plan in &planned {
            let account = plan.ready.account();
            if let Entry::Vacant(entry) = gauges.entry(account) {
                if self.interrupt.wait(Duration::ZERO).await {
                    return;
                }
                let profile_dir = plan
                    .ready
                    .profile
                    .as_ref()
                    .map(|profile| profile.path.as_path());
                entry.insert(Gate::read(account, profile_dir).await);
            }
        }

        for (index, plan) in planned.iter().enumerate() {
            let PlannedLane {
                name: lane,
                cards,
                ready,
            } = plan;
            let account = ready.account();
            let Some(gauge) = gauges.get_mut(&account) else {
                eprintln!("cm run: {account} has no weekly gauge for {lane}");
                continue;
            };
            let push_through = config.entries.valid.get(&account.to_string());
            for card in *cards {
                if self.interrupt.wait(Duration::ZERO).await {
                    return;
                }
                let mut can_start = |phase| {
                    let held_lanes = planned[index..]
                        .iter()
                        .filter(|candidate| candidate.ready.account() == account)
                        .map(|candidate| candidate.name);
                    gauge.can_start(account, push_through, tokens::now(), held_lanes, phase)
                };
                if !can_start(StartPhase::BeforeSetup) {
                    continue;
                }
                let launch = match Id::random() {
                    Ok(launch) => launch,
                    Err(error) => {
                        eprintln!("cm run: starts: {lane}: no launch randomness: {error}");
                        break;
                    }
                };
                let mut announcement = None;
                let started = start(ctx, epoch, lane, card, &launch, ready, || {
                    can_start(StartPhase::BeforeSend(&mut announcement))
                })
                .await;
                if let Some(message) = announcement {
                    eprintln!("{message}");
                }
                if let Err(error) = started {
                    eprintln!("cm run: starts: {lane} launch={launch} card={card}: {error}");
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    harnesses: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    lanes: BTreeMap<String, Lane>,
}

#[derive(Default)]
struct Entries {
    valid: BTreeMap<String, PushThrough>,
    held: BTreeSet<String>,
}

impl Settings {
    fn lane(&self, lane: &str) -> Option<&Lane> {
        self.lanes
            .iter()
            .find_map(|(name, config)| same(name, lane).then_some(config))
    }

    fn push_through(
        &self,
        value: &Spanned<DeValue<'_>>,
        table: Option<&crate::lanes::Lanes>,
        path: &Path,
        input: &str,
    ) -> Entries {
        let (entries, array) = match value.get_ref() {
            DeValue::Array(entries) => (entries.as_ref(), true),
            _ => (std::slice::from_ref(value), false),
        };
        if entries.is_empty() {
            return Entries::default();
        }
        let mut accounts = BTreeSet::new();
        for row in table.into_iter().flat_map(|table| &table.body.lanes) {
            let (lane, harness) = match row {
                types::LaneRow::ModelLane(row) => (&row.lane.name, Some(&row.kit.harness)),
                types::LaneRow::PersonLane(row) => {
                    (&row.lane.name, row.kit.as_ref().map(|kit| &kit.harness))
                }
                types::LaneRow::ScriptLane(row) => {
                    (&row.lane.name, row.kit.as_ref().map(|kit| &kit.harness))
                }
            };
            let Some(harness) = harness else {
                continue;
            };
            let profile = self.lane(lane).and_then(|config| config.profile.as_deref());
            match Account::for_harness(harness, profile) {
                Ok(account) => {
                    accounts.insert(account.to_string());
                }
                Err(error) => eprintln!("cm run: settings: {}: {lane}: {error}", path.display()),
            }
        }
        let mut seen = BTreeSet::new();
        let mut duplicates = BTreeSet::new();
        for name in entries
            .iter()
            .filter_map(|entry| entry.get_ref().get("account")?.get_ref().as_str())
        {
            if !seen.insert(name) {
                duplicates.insert(name);
            }
        }
        let mut held = BTreeSet::new();
        let mut valid = BTreeMap::new();
        for (index, entry) in entries.iter().enumerate() {
            let mut faults = Vec::new();
            if !array {
                faults.push(EntryError::ExpectedArray);
            }
            let mut name = None;
            let mut from = None;
            let mut until = None;
            if let Some(fields) = entry.get_ref().as_table() {
                for field in fields
                    .keys()
                    .map(|key| key.get_ref().as_ref())
                    .filter(|key| !matches!(*key, "account" | "from" | "until"))
                {
                    faults.push(EntryError::UnknownKey(field));
                }
                name = fields
                    .get("account")
                    .and_then(|value| value.get_ref().as_str());
                match name {
                    Some(name) => {
                        if table.is_some() && !accounts.contains(name) {
                            faults.push(EntryError::UnknownAccount);
                        }
                        if duplicates.contains(name) {
                            faults.push(EntryError::DuplicateAccount);
                        }
                    }
                    None => faults.push(EntryError::MissingAccount),
                }
                if let Some(value) = fields.get("from") {
                    from = entry_time("from", value.get_ref(), &mut faults);
                } else {
                    faults.push(EntryError::MissingFrom);
                }
                until = fields
                    .get("until")
                    .and_then(|value| entry_time("until", value.get_ref(), &mut faults));
            } else {
                faults.push(EntryError::ExpectedTable);
            }
            if faults.is_empty()
                && let (Some(name), Some(from)) = (name, from)
            {
                valid.insert(name.to_owned(), PushThrough { from, until });
                continue;
            }
            let label = name.map_or_else(String::new, |name| format!(" ({name:?})"));
            let action = match name.filter(|name| accounts.contains(*name)) {
                Some(name) => {
                    held.insert(name.to_owned());
                    ". Starts held for this account"
                }
                None => "",
            };
            let suggestion = if faults
                .iter()
                .any(|fault| matches!(fault, EntryError::MissingFrom))
            {
                let today = time::OffsetDateTime::now_utc().date().to_string();
                let account = toml::Value::String(name.unwrap_or("<account>").to_owned());
                let end = until.map_or_else(String::new, |until| format!(", until = \"{until}\""));
                format!(
                    ". Add from, for example {{ account = {account}, from = \"{today}\"{end} }}"
                )
            } else {
                String::new()
            };
            let faults = faults
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(". ");
            let entry = EntryText { entry, input };
            eprintln!(
                "cm run: settings: {}: push_through entry {}{label}: {faults}{action}. Got {entry}{suggestion}",
                path.display(),
                index + 1
            );
        }
        Entries { valid, held }
    }
}

enum EntryError<'a> {
    ExpectedArray,
    ExpectedTable,
    UnknownKey(&'a str),
    MissingAccount,
    UnknownAccount,
    DuplicateAccount,
    MissingFrom,
    TimeNotString(&'static str),
    InvalidTime(&'static str, &'a str, TimeError),
}

impl fmt::Display for EntryError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExpectedArray => f.write_str("push_through must be an array of entries"),
            Self::ExpectedTable => {
                f.write_str("expected a table with account, from and optional until")
            }
            Self::UnknownKey(key) => write!(f, "unknown key {key:?}"),
            Self::MissingAccount => f.write_str("account is required and must be a string"),
            Self::UnknownAccount => f.write_str("no lane in the lane table has this account"),
            Self::DuplicateAccount => f.write_str("account is named twice"),
            Self::MissingFrom => f.write_str("from is required"),
            Self::TimeNotString(field) => {
                write!(f, "{field} must be a date or RFC 3339 time string")
            }
            Self::InvalidTime(field, text, error) => {
                write!(
                    f,
                    "{field} {text:?} must be a date or RFC 3339 time: {error}"
                )
            }
        }
    }
}

fn entry_time<'a>(
    field: &'static str,
    value: &'a DeValue<'_>,
    faults: &mut Vec<EntryError<'a>>,
) -> Option<Timestamp> {
    let Some(text) = value.as_str() else {
        faults.push(EntryError::TimeNotString(field));
        return None;
    };
    match Timestamp::parse(text) {
        Ok(time) => Some(time),
        Err(error) => {
            faults.push(EntryError::InvalidTime(field, text, error));
            None
        }
    }
}

struct EntryText<'a, 'i> {
    entry: &'a Spanned<DeValue<'i>>,
    input: &'i str,
}

impl fmt::Display for EntryText<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let input = self.input;
        // Table spans can cover only a header or a dotted key. Walk their fields
        // so the diagnostic includes values declared under those keys.
        match self.entry.get_ref() {
            DeValue::Table(table) => {
                f.write_str("{")?;
                for (index, (key, entry)) in table.iter().enumerate() {
                    let separator = if index == 0 { " " } else { ", " };
                    write!(
                        f,
                        "{separator}{} = {}",
                        &input[key.span()],
                        Self { entry, input }
                    )?;
                }
                f.write_str(" }")
            }
            DeValue::Array(array) => {
                f.write_str("[")?;
                for (index, entry) in array.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}", Self { entry, input })?;
                }
                f.write_str("]")
            }
            _ => f.write_str(&input[self.entry.span()]),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lane {
    origin: Option<String>,
    worktrees: Option<PathBuf>,
    logs: Option<PathBuf>,
    profile: Option<String>,
}

fn read_lanes(path: &Path) -> Result<crate::lanes::Lanes, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    crate::lanes::parse(&text, &path.display().to_string())
}

fn read_settings(
    path: &Path,
    lanes: Option<&crate::lanes::Lanes>,
) -> Result<(Settings, Entries), Error> {
    let input = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    let at_path = |error| Error::Input(format!("{}: {error}", path.display()));
    let mut root = DeTable::parse(&input).map_err(at_path)?;
    // Validate the entries as TOML syntax. Deserializing into toml::Value can
    // interpret a literal datetime marker key as a datetime and lose the table.
    let push_through = root.get_mut().remove("push_through");
    let runner = Settings::deserialize(Deserializer::from(root)).map_err(|mut error| {
        error.set_input(Some(&input));
        at_path(error)
    })?;
    let entries = push_through.map_or_else(Entries::default, |value| {
        runner.push_through(&value, lanes, path, &input)
    });
    Ok((runner, entries))
}

struct Profile<'a> {
    name: &'a str,
    path: PathBuf,
}

impl<'a> Profile<'a> {
    fn read(name: &'a str) -> Result<Self, Error> {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| Error::Input("HOME is needed to find the Claude profile".to_owned()))?;
        let path = PathBuf::from(home).join(format!(".claude-{name}"));
        let path = std::path::absolute(&path).map_err(|e| Error::io(&path, e))?;
        let dir = fs::metadata(&path).map_err(|e| Error::io(&path, e))?;
        if !dir.is_dir() {
            return Err(Error::Input(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        Ok(Self { name, path })
    }
}

struct Ready<'a> {
    origin: &'a str,
    worktrees: &'a Path,
    logs: &'a Path,
    profile: Option<Profile<'a>>,
    command: Vec<String>,
    direct: bool,
}

impl<'a> Ready<'a> {
    fn lane(
        table: &crate::lanes::Lanes,
        settings: &'a Settings,
        lane: &str,
    ) -> Result<Self, Error> {
        let row = table.body.lanes.iter().find_map(|row| match row {
            types::LaneRow::ModelLane(row) if same(&row.lane.name, lane) => Some(row),
            _ => None,
        });
        let row = row.ok_or_else(|| Error::Input("no model row in the lane table".to_owned()))?;
        let kit = &row.kit;
        let config = settings.lane(lane);
        let command = settings
            .harnesses
            .get(&kit.harness)
            .filter(|args| args.first().is_some_and(|program| !program.is_empty()));
        let origin = config
            .and_then(|c| c.origin.as_deref())
            .filter(|s| !s.trim().is_empty());
        let worktrees = config
            .and_then(|c| c.worktrees.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let logs = config
            .and_then(|c| c.logs.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let profile = config.and_then(|c| c.profile.as_deref());
        let profile = Account::for_harness(&kit.harness, profile)
            .map_err(|error| Error::Input(error.to_string()))
            .and_then(|account| match account {
                Account::Codex => Ok(None),
                Account::Claude(name) => Profile::read(name).map(Some),
            });
        let origin = match origin {
            None => Err("no origin in settings"),
            Some(origin) if absolute_or_remote(origin) => Ok(origin),
            Some(_) => Err("origin must be an absolute path or a network address"),
        };
        match (command, origin, worktrees, logs, profile) {
            (Some(args), Ok(origin), Some(worktrees), Some(logs), Ok(profile)) => Ok(Self {
                origin,
                worktrees,
                logs,
                profile,
                command: args.iter().map(|arg| fill(arg, kit)).collect(),
                direct: row.lane.adopts,
            }),
            (command, origin, worktrees, logs, profile) => {
                let problems = [
                    command
                        .is_none()
                        .then(|| format!("harness {} has no command in settings", kit.harness)),
                    origin.err().map(str::to_owned),
                    worktrees
                        .is_none()
                        .then(|| "no worktrees in settings".to_owned()),
                    logs.is_none().then(|| "no logs in settings".to_owned()),
                    profile.err().map(|error| error.to_string()),
                ];
                Err(Error::Input(
                    problems
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(", "),
                ))
            }
        }
    }

    fn account(&self) -> Account<'_> {
        match &self.profile {
            Some(profile) => Account::Claude(profile.name),
            None => Account::Codex,
        }
    }

    fn spawn(
        &self,
        epoch: &Id,
        lane: &str,
        card: &str,
        launch: &Id,
        clone: &Path,
    ) -> Result<(), Error> {
        fs::create_dir_all(self.worktrees).map_err(|e| Error::io(self.worktrees, e))?;
        let mut git = git::command(self.worktrees);
        let failed = |why| Error::Tool {
            command: format!("git clone into {}", clone.display()),
            why,
        };
        let output = git
            // Ctrl-C on the loop must let a confirmed start finish cloning.
            .process_group(0)
            // Use Git's transport for local paths too, so attempts share no objects on disk.
            .args(["clone", "--no-local", "--"])
            .arg(self.origin)
            .arg(clone)
            .output()
            .map_err(|e| failed(e.to_string()))?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr);
            return Err(failed(format!("{}: {}", output.status, why.trim())));
        }
        fs::create_dir_all(self.logs).map_err(|e| Error::io(self.logs, e))?;
        let log_path = self.logs.join(format!("{launch}.log"));
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| Error::io(&log_path, e))?;
        let stderr = log.try_clone().map_err(|e| Error::io(&log_path, e))?;
        let cm =
            std::env::current_exe().map_err(|e| Error::Input(format!("cannot find cm: {e}")))?;
        let tokens = tokens::root()?;
        let tokens = std::path::absolute(&tokens).map_err(|e| Error::io(&tokens, e))?;
        let mut command = tokio::process::Command::new(cm);
        command.args(["--epoch", epoch.as_str(), "work"]);
        if self.direct {
            command.arg("--direct");
        }
        command
            .arg("--worktree")
            .arg(clone)
            .args([
                "--lane",
                lane,
                "--launch",
                launch.as_str(),
                "--card",
                card,
                "--",
            ])
            .args(&self.command)
            .current_dir(clone)
            .env("CM_TOKEN_DIR", tokens)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr))
            .process_group(0);
        if let Some(profile) = &self.profile {
            command.env("CLAUDE_CONFIG_DIR", &profile.path);
        } else {
            command.env_remove("CLAUDE_CONFIG_DIR");
        }
        // Dropping Tokio's child handle leaves the process running and lets the runtime
        // reap it if it exits while the loop is still alive. No task waits for a worker.
        drop(command.spawn().map_err(|e| Error::Tool {
            command: "cm work".to_owned(),
            why: e.to_string(),
        })?);
        Ok(())
    }
}

/// Git accepts both URLs and SSH addresses of the form `[user@]host:path`.
/// A slash before the first colon makes a relative argument a local path.
fn absolute_or_remote(origin: &str) -> bool {
    Path::new(origin).is_absolute()
        || origin
            .split_once(':')
            .is_some_and(|(host, path)| !host.is_empty() && !host.contains('/') && !path.is_empty())
}

fn fill(arg: &str, kit: &types::KitRow) -> String {
    let mut filled = String::with_capacity(arg.len());
    for part in arg.split_inclusive('}') {
        if let Some(prefix) = part.strip_suffix("{model}") {
            filled.push_str(prefix);
            filled.push_str(&kit.model);
        } else if let Some(prefix) = part.strip_suffix("{effort}") {
            filled.push_str(prefix);
            filled.push_str(&kit.effort);
        } else {
            filled.push_str(part);
        }
    }
    filled
}

async fn start(
    ctx: &Ctx,
    epoch: &Id,
    lane: &str,
    card: &str,
    launch: &Id,
    ready: &Ready<'_>,
    authorize: impl FnOnce() -> bool,
) -> Result<(), Error> {
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let mut authorize = Some(authorize);
    let started = api::patiently(|| {
        let run = with(epoch, "run")?;
        let body = &body;
        let authorize = authorize.take();
        Ok(async move {
            // Client setup reads the token and can cross the boundary. Authorize
            // the first send here, then retry that same start even past expiry.
            if let Some(authorize) = authorize
                && !authorize()
            {
                return Ok(None);
            }
            call!(run, record_start, epoch.as_str(), lane, body).map(Some)
        })
    })
    .await?;
    let Some(started) = started else {
        return Ok(());
    };
    if !same(&started.launch, launch.as_str()) || !same(&started.lane, lane) {
        return Err(Error::BadReply {
            operation: "record_start",
            why: format!(
                "confirmed launch {} on lane {}, expected {launch} on {lane}",
                started.launch, started.lane
            ),
        });
    }
    let clone = ready.worktrees.join(launch.as_str());
    let clone = std::path::absolute(&clone).map_err(|e| Error::io(&clone, e))?;
    ready.spawn(epoch, lane, card, launch, &clone)?;
    let profile = ready.profile.as_ref().map(|profile| profile.name);
    let clone = clone.display().to_string();
    ctx.show(
        &serde_json::json!({"lane": lane, "launch": launch, "card": card, "profile": profile, "clone": clone}),
        || format!("lane={lane} launch={launch} card={card} profile={} clone={clone}", profile.unwrap_or("-")),
    )
}
