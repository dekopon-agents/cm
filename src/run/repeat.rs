//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::signal::unix::{Signal, SignalKind, signal};

use super::gauge::{Account, AccountError, Gate, Permission, ResetTime};
use super::{Mode, RUN_WORKER_LAUNCH, wanted};
use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::tokens;
use crate::worktree::Checkout;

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
        let table = read_lanes(lanes).map_err(|error| eprintln!("cm run: lanes: {error}"));
        let config = read_settings(settings)
            .and_then(|runner| {
                let Some(table) = table.ok() else {
                    return Ok(None);
                };
                let push_through = runner
                    .push_through(&table)
                    .map_err(|error| Error::Input(format!("{}: {error}", settings.display())))?;
                Ok(Some(Config {
                    table,
                    runner,
                    push_through,
                }))
            })
            .unwrap_or_else(|error| {
                eprintln!("cm run: settings: {error}");
                None
            });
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
    push_through: BTreeMap<String, ResetTime>,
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
            if gauge.held() {
                continue;
            }
            let until = config.push_through.get(&account.to_string());
            for card in *cards {
                if self.interrupt.wait(Duration::ZERO).await {
                    return;
                }
                let launch = match Id::random() {
                    Ok(launch) => launch,
                    Err(error) => {
                        eprintln!("cm run: starts: {lane}: no launch randomness: {error}");
                        break;
                    }
                };
                let mut permission = || {
                    let held_lanes = planned[index..]
                        .iter()
                        .filter(|candidate| candidate.ready.account() == account)
                        .map(|candidate| candidate.name);
                    gauge.permission(account, until, tokens::now(), held_lanes)
                };
                if matches!(permission(), Permission::Hold) {
                    break;
                }

                let mut pushed_through = None;
                let started = start(
                    ctx,
                    epoch,
                    lane,
                    card,
                    &launch,
                    ready,
                    || match permission() {
                        Permission::Start => true,
                        Permission::PushThrough(until) => {
                            pushed_through = Some(until);
                            true
                        }
                        Permission::Hold => false,
                    },
                )
                .await;
                if let Some(until) = pushed_through {
                    gauge.announce(account, until);
                }
                if let Err(error) = started {
                    eprintln!("cm run: starts: {lane} launch={launch} card={card}: {error}");
                }
                if gauge.held() {
                    break;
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
    #[serde(default)]
    push_through: Vec<toml::Value>,
}

impl Settings {
    fn lane(&self, lane: &str) -> Option<&Lane> {
        self.lanes
            .iter()
            .find_map(|(name, config)| same(name, lane).then_some(config))
    }

    fn harness(&self, name: &str) -> Option<&[String]> {
        self.harnesses
            .get(name)
            .filter(|args| args.first().is_some_and(|program| !program.is_empty()))
            .map(Vec::as_slice)
    }

    fn push_through(
        &self,
        table: &crate::lanes::Lanes,
    ) -> Result<BTreeMap<String, ResetTime>, Error> {
        let mut entries = BTreeMap::new();
        if self.push_through.is_empty() {
            return Ok(entries);
        }
        let mut accounts = BTreeSet::new();
        let mut unassigned = Vec::new();
        for row in &table.body.lanes {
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
                Err(error) => unassigned.push((lane, error)),
            }
        }
        let mut seen = BTreeSet::new();
        let mut problems = Vec::new();
        for (index, entry) in self.push_through.iter().enumerate() {
            let label = format!("push_through entry {}", index + 1);
            let Some(fields) = entry.as_table() else {
                problems.push(format!(
                    "{label} {entry}: expected a table with account and until"
                ));
                continue;
            };
            let name = fields.get("account").and_then(toml::Value::as_str);
            let label = match name {
                Some(name) => format!("{label} ({name:?})"),
                None => label,
            };
            let mut problem = |why| problems.push(format!("{label}: {why}"));
            for field in fields
                .keys()
                .filter(|key| !matches!(key.as_str(), "account" | "until"))
            {
                problem(format!("unknown key {field:?}"));
            }
            match name {
                Some(name) => {
                    if !accounts.contains(name) {
                        problem(format!("no lane in the lane table has account {name:?}"));
                    }
                    if !seen.insert(name) {
                        problem(format!("account {name:?} is named twice"));
                    }
                }
                None => problem("account is required and must be a string".to_owned()),
            }
            let until = match fields.get("until").and_then(toml::Value::as_str) {
                Some(value) => match ResetTime::parse(value) {
                    Ok(until) => Some(until),
                    Err(error) => {
                        problem(format!("until {value:?} must be an RFC 3339 time: {error}"));
                        None
                    }
                },
                None => {
                    problem("until is required and must be an RFC 3339 time string".to_owned());
                    None
                }
            };
            if let (Some(name), Some(until)) = (name, until) {
                entries.insert(name.to_owned(), until);
            }
        }
        if problems.is_empty() {
            Ok(entries)
        } else {
            // Refusing the settings skips Ready, which normally explains these lane errors.
            problems.extend(
                unassigned
                    .into_iter()
                    .map(|(lane, error)| format!("{lane}: {error}")),
            );
            Err(Error::Input(problems.join(". ")))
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

impl Lane {
    fn worktrees(&self) -> Option<&Path> {
        self.worktrees
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
    }
}

fn origin(config: Option<&Lane>) -> Result<&str, &'static str> {
    match config
        .and_then(|c| c.origin.as_deref())
        .filter(|s| !s.trim().is_empty())
    {
        None => Err("no origin in settings"),
        Some(origin) if absolute_or_remote(origin) => Ok(origin),
        Some(_) => Err("origin must be an absolute path or a network address"),
    }
}

pub(crate) fn read_lanes(path: &Path) -> Result<crate::lanes::Lanes, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    crate::lanes::parse(&text, &path.display().to_string())
}

fn read_settings(path: &Path) -> Result<Settings, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    toml::from_str(&text).map_err(|e| Error::Input(format!("{}: {e}", path.display())))
}

struct Profile {
    name: String,
    path: PathBuf,
}

impl Profile {
    fn read(name: &str) -> Result<Self, Error> {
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
        Ok(Self {
            name: name.to_owned(),
            path,
        })
    }
}

fn profile(account: Account<'_>) -> Result<Option<Profile>, Error> {
    match account {
        Account::Codex => Ok(None),
        Account::Claude(name) => Profile::read(name).map(Some),
    }
}

fn account_for(profile: Option<&Profile>) -> Account<'_> {
    profile.map_or(Account::Codex, |profile| Account::Claude(&profile.name))
}

pub(crate) struct WorkerPlan {
    pub(crate) dir: PathBuf,
    pub(crate) origin: Option<String>,
    pub(crate) command: Vec<String>,
    pub(crate) adopts: bool,
    profile: Option<Profile>,
    start: ManualStart,
}

enum ManualStart {
    Unmetered,
    Metered { until: Option<ResetTime> },
}

impl WorkerPlan {
    pub(crate) fn explicit(dir: PathBuf, command: Vec<String>) -> Self {
        Self {
            dir,
            origin: None,
            command,
            adopts: false,
            profile: None,
            start: ManualStart::Unmetered,
        }
    }

    pub(crate) fn profile_dir(&self) -> Option<&Path> {
        self.profile.as_ref().map(|profile| profile.path.as_path())
    }

    pub(crate) async fn start_gate(&self) -> Option<WorkerGate<'_>> {
        let ManualStart::Metered { until } = &self.start else {
            return None;
        };
        let account = account_for(self.profile.as_ref());
        let gate = Gate::read_for("cm work", account, self.profile_dir()).await;
        Some(WorkerGate {
            account,
            until: until.as_ref(),
            gate,
        })
    }
}

pub(crate) struct WorkerGate<'a> {
    account: Account<'a>,
    until: Option<&'a ResetTime>,
    gate: Gate,
}

impl<'a> WorkerGate<'a> {
    pub(crate) fn authorize(mut self, lane: &'a Id) -> Result<Option<impl FnOnce() + 'a>, Error> {
        let account = self.account;
        match self.gate.permission(
            account,
            self.until,
            tokens::now(),
            std::iter::once(lane.as_str()),
        ) {
            Permission::Start => Ok(None),
            Permission::PushThrough(until) => Ok(Some(move || self.gate.announce(account, until))),
            Permission::Hold => Err(Error::WorkerStartHeld {
                lane: lane.clone(),
                account: account.to_string(),
            }),
        }
    }
}

/// A recognizable model CLI must use the provider whose weekly gauge authorizes the start.
fn command_account(command: &[String], account: Option<Account<'_>>) -> Result<(), String> {
    match command
        .first()
        .and_then(|arg| Path::new(arg).file_name())
        .and_then(|name| name.to_str())
    {
        Some(provider @ ("codex" | "claude"))
            if account.map(Account::provider) != Some(provider) =>
        {
            let account = account.map_or_else(
                || "no model account".to_owned(),
                |account| account.to_string(),
            );
            Err(format!(
                "command runs {provider}, but the lane has {account}"
            ))
        }
        _ => Ok(()),
    }
}

pub(crate) enum WorkerSettings {
    Unused,
    Required(PathBuf),
    Default(PathBuf),
}

impl WorkerSettings {
    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::Unused => None,
            Self::Required(path) | Self::Default(path) => Some(path),
        }
    }

    fn read(&self) -> Result<Option<Settings>, Error> {
        match self {
            Self::Unused => Ok(None),
            Self::Required(path) => read_settings(path).map(Some),
            Self::Default(path) => match read_settings(path) {
                Err(Error::Io { why, .. }) if why.kind() == std::io::ErrorKind::NotFound => {
                    Ok(None)
                }
                result => result.map(Some),
            },
        }
    }
}

/// Resolve only the defaults used by a manual worker. Its output stays on the terminal.
pub(crate) fn manual(
    lane: &Id,
    launch: &Id,
    table: &crate::lanes::Lanes,
    settings: &WorkerSettings,
    checkout: Checkout,
    command: Vec<String>,
    new_start: bool,
) -> Result<WorkerPlan, Error> {
    let (head, kit, model_lane) = table
        .body
        .lanes
        .iter()
        .map(|row| match row {
            types::LaneRow::ModelLane(row) => {
                let kit = &row.kit;
                (
                    &row.lane,
                    Some((&kit.harness, &kit.model, &kit.effort)),
                    true,
                )
            }
            types::LaneRow::PersonLane(row) => (
                &row.lane,
                row.kit
                    .as_ref()
                    .map(|kit| (&kit.harness, &kit.model, &kit.effort)),
                false,
            ),
            types::LaneRow::ScriptLane(row) => (
                &row.lane,
                row.kit
                    .as_ref()
                    .map(|kit| (&kit.harness, &kit.model, &kit.effort)),
                false,
            ),
        })
        .find(|(head, _, _)| same(&head.name, lane.as_str()))
        .ok_or_else(|| Error::UnknownWorkerLane(lane.clone()))?;
    let runner = settings.read()?;
    let config = runner.as_ref().and_then(|s| s.lane(lane.as_str()));
    let checkout = match (checkout, config.and_then(Lane::worktrees)) {
        (Checkout::Default, Some(root)) => Checkout::find(Some(root.join(launch.as_str())))?,
        (checkout, _) => checkout,
    };
    let (dir, origin) = match checkout {
        Checkout::Existing(dir) => (Ok(dir), Ok(None)),
        Checkout::Missing(dir) => (Ok(dir), origin(config).map(|url| Some(url.to_owned()))),
        Checkout::Default => (
            Err("no worktrees in settings. Give --worktree"),
            origin(config).map(|url| Some(url.to_owned())),
        ),
    };
    let configured_command = command.is_empty();
    let command = match (configured_command, kit) {
        (false, _) => Ok(command),
        (true, Some((harness, model, effort))) => runner
            .as_ref()
            .and_then(|s| s.harness(harness))
            .map(|args| args.iter().map(|arg| fill(arg, model, effort)).collect())
            .ok_or_else(|| format!("harness {harness} has no command in settings")),
        (true, None) => Err("the lane has no harness. Give `-- <command>`".to_owned()),
    };
    let profile_name = config.and_then(|lane| lane.profile.as_deref());
    let account = match kit {
        Some((harness, ..))
            if new_start
                || configured_command
                || (harness == "claude-print" && profile_name.is_some()) =>
        {
            match Account::for_harness(harness, profile_name) {
                Err(AccountError::UnsupportedHarness(_)) if !model_lane && !configured_command => {
                    Ok(None)
                }
                account => account.map(Some),
            }
        }
        _ => Ok(None),
    };
    let metered = new_start && !matches!(account, Ok(None));
    let command = command.and_then(|command| {
        if new_start && let Ok(account) = &account {
            command_account(&command, *account)?;
        }
        Ok(command)
    });
    let profile = match account {
        Ok(Some(account)) => profile(account).map_err(|error| error.to_string()),
        Ok(None) => Ok(None),
        Err(error) => Err(error.to_string()),
    };
    let push_through = match (metered, &runner, settings.path()) {
        (true, Some(runner), Some(path)) => runner
            .push_through(table)
            .map_err(|error| format!("{}: {error}", path.display())),
        _ => Ok(BTreeMap::new()),
    };
    match (dir, origin, command, profile, push_through) {
        (Ok(dir), Ok(origin), Ok(command), Ok(profile), Ok(mut push_through)) => Ok(WorkerPlan {
            dir,
            origin,
            command,
            adopts: head.adopts,
            start: if metered {
                ManualStart::Metered {
                    until: push_through.remove(&account_for(profile.as_ref()).to_string()),
                }
            } else {
                ManualStart::Unmetered
            },
            profile,
        }),
        (dir, origin, command, profile, push_through) => Err(Error::WorkerSettings {
            lane: lane.clone(),
            problems: [
                dir.err().map(str::to_owned),
                origin.err().map(str::to_owned),
                command.err(),
                profile.err(),
                push_through.err(),
            ]
            .into_iter()
            .flatten()
            .collect(),
        }),
    }
}

struct Ready<'a> {
    origin: &'a str,
    worktrees: &'a Path,
    logs: &'a Path,
    profile: Option<Profile>,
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
        let command = settings.harness(&kit.harness);
        let origin = origin(config);
        let worktrees = config.and_then(Lane::worktrees);
        let logs = config
            .and_then(|c| c.logs.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let profile = Account::for_harness(
            &kit.harness,
            config.and_then(|lane| lane.profile.as_deref()),
        )
        .map_err(|error| Error::Input(error.to_string()))
        .and_then(profile);
        match (command, origin, worktrees, logs, profile) {
            (Some(args), Ok(origin), Some(worktrees), Some(logs), Ok(profile)) => Ok(Self {
                origin,
                worktrees,
                logs,
                profile,
                command: args
                    .iter()
                    .map(|arg| fill(arg, &kit.model, &kit.effort))
                    .collect(),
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
        account_for(self.profile.as_ref())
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
            .env(RUN_WORKER_LAUNCH, launch.as_str())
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

fn fill(arg: &str, model: &str, effort: &str) -> String {
    let mut filled = String::with_capacity(arg.len());
    for part in arg.split_inclusive('}') {
        if let Some(prefix) = part.strip_suffix("{model}") {
            filled.push_str(prefix);
            filled.push_str(model);
        } else if let Some(prefix) = part.strip_suffix("{effort}") {
            filled.push_str(prefix);
            filled.push_str(effort);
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
    let profile = ready.profile.as_ref().map(|profile| profile.name.as_str());
    let clone = clone.display().to_string();
    ctx.show(
        &serde_json::json!({"lane": lane, "launch": launch, "card": card, "profile": profile, "clone": clone}),
        || format!("lane={lane} launch={launch} card={card} profile={} clone={clone}", profile.unwrap_or("-")),
    )
}
