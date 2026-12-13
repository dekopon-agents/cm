//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use tokio::signal::unix::{Signal, SignalKind, signal};

use super::gauge::{Account, AccountError, Gate, Permission, ResetTime};
use super::setup::{History, Lanes as SetupLanes, Launch, Starts, log_path};
use super::{DEFAULT_CEILING, DemandTime, Mode, RUN_WORKER_LAUNCH, reviews, stamp, wanted};
use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::setup::{self, Outcome, Stage};
use crate::telemetry::{self, Span};
use crate::tokens;
use crate::work::CloneOrigins;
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
    let mut setups = SetupLanes::default();
    let mut history = History::open(epoch)?;
    let mut registered = BTreeSet::new();
    while !interrupt.wait(Duration::ZERO).await {
        let began = Instant::now();
        let pass_time = SystemTime::now();
        eprintln!("cm run: pass at {}", stamp(tokens::now()));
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
                let repositories = runner
                    .repository_origins()
                    .map_err(|error| Error::Input(format!("{}: {error}", settings.display())))?;
                let Some(table) = table.ok() else {
                    return Ok(None);
                };
                let push_through = runner
                    .push_through(&table)
                    .map_err(|error| Error::Input(format!("{}: {error}", settings.display())))?;
                Ok(Some(Config {
                    table,
                    runner,
                    repositories,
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
        // A temporary settings error, or a new log directory, does not make
        // previously observed clone failures eligible for the watchdog.
        if let Some(config) = &config {
            for (lane, settings) in &config.runner.lanes {
                if let Some(logs) = &settings.logs
                    && !logs.as_os_str().is_empty()
                {
                    let location = (lane.to_ascii_lowercase(), logs.clone());
                    if !registered.contains(&location) {
                        match history.register(lane, logs) {
                            Ok(()) => {
                                registered.insert(location);
                            }
                            Err(error) => {
                                eprintln!("cm run: cannot register setup logs on {lane}: {error}")
                            }
                        }
                    }
                }
            }
        }
        let mut printed = BTreeSet::new();
        let pass = Pass {
            config: config.as_ref(),
            interrupt: &mut interrupt,
            setups: &mut setups,
            history: &mut history,
            printed: &mut printed,
            began: pass_time,
            every,
        };
        super::pass(ctx, epoch, Mode::Loop(pass)).await?;
        setups.print_holds(&mut printed);
        if interrupt.wait(every.saturating_sub(began.elapsed())).await {
            break;
        }
    }
    Ok(())
}

pub(super) struct Pass<'a> {
    config: Option<&'a Config>,
    interrupt: &'a mut Interrupt,
    setups: &'a mut SetupLanes,
    history: &'a mut History,
    printed: &'a mut BTreeSet<String>,
    began: SystemTime,
    every: Duration,
}

struct Config {
    table: crate::lanes::Lanes,
    runner: Settings,
    repositories: Option<BTreeMap<String, String>>,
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

    pub(super) fn refresh_setups(&mut self, events: &[types::Logged]) {
        self.history.recover(events);
        self.refresh_outcomes();
    }

    fn refresh_outcomes(&mut self) {
        self.history.refresh();
        self.setups.refresh(self.history, self.every);
        self.setups.print_holds(self.printed);
    }

    pub(super) fn setup_failure(&self, launch: &str) -> Option<(SystemTime, Stage)> {
        self.history.failure(launch)
    }

    pub(super) async fn starts(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &[types::LaneDemand],
        events: &[types::Logged],
        demand: DemandTime,
    ) {
        let Some(config) = self.config else {
            return;
        };
        let mut planned = Vec::new();
        for row in lanes {
            let lane = row.lane.as_str();
            if matches!(
                self.setups.starts(self.history, lane, self.began),
                Starts::Hold
            ) {
                continue;
            }
            let setup_failure = |launch: &str| self.setup_failure(launch);
            let (Some(cards), Some(capacity_left)) = (
                wanted(
                    row,
                    Some(events),
                    demand,
                    config.runner.run.ceiling,
                    setup_failure,
                ),
                row.capacity_left,
            ) else {
                continue;
            };
            if cards.is_empty() {
                if !row.claimable.is_empty() {
                    eprintln!(
                        "cm run: hold: {lane} claimable={} capacity_left={capacity_left} starts_pending={} (capacity or hourly ceiling)",
                        row.claimable.len(),
                        row.starts_pending,
                    );
                }
                continue;
            }
            if self.interrupt.wait(Duration::ZERO).await {
                return;
            }
            let ready = match Ready::lane(config, lane) {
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
                entry.insert(Gate::read(account, profile_dir));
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
            let until = config.push_through.get(&account.to_string());
            for card in *cards {
                if gauge.held() {
                    break;
                }
                if self.interrupt.wait(Duration::ZERO).await {
                    return;
                }
                // This is the final setup hold check for this card, before we
                // draw a launch ID. Once it passes, the start is in flight.
                // A third failure recorded later holds the lane's next card.
                self.refresh_outcomes();
                let retry = match self.setups.starts(self.history, lane, self.began) {
                    Starts::Open => false,
                    Starts::Hold => break,
                    Starts::Retry => true,
                };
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
                let trace = Span::new(
                    "cm.start",
                    Some(telemetry::Launch {
                        id: Some(launch.as_str()),
                        card: None,
                        lane,
                        account: Some(&account.to_string()),
                    }),
                );
                trace.requested_card(card);
                let started = trace
                    .result(async {
                        let confirmed =
                            confirm_start(epoch, lane, &launch, || match permission() {
                                Permission::Start => true,
                                Permission::PushThrough(until) => {
                                    pushed_through = Some(until);
                                    true
                                }
                                Permission::Hold => false,
                            })
                            .await?;
                        if !confirmed {
                            trace.outcome("authorization_expired");
                            return Ok(None);
                        }
                        self.history.confirm(lane, &launch, ready.logs);
                        launch_worker(ctx, epoch, plan, card, &launch, events).map(Some)
                    })
                    .await;
                if let Some(until) = pushed_through {
                    gauge.announce(account, until);
                }
                match started {
                    Ok(None) => break,
                    Ok(Some(Launch::SetupFailed { at, outcome })) => {
                        trace.error("setup failed");
                        self.history.record(&launch, at, outcome);
                        break;
                    }
                    Ok(Some(Launch::Worker)) => {
                        if retry {
                            break;
                        }
                    }
                    Err(error) => {
                        eprintln!("cm run: starts: {lane} launch={launch} card={card}: {error}");
                    }
                }
            }
            if gauge.held() {
                eprintln!("cm run: hold: {lane}: {account} gauge held");
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    run: RunSettings,
    #[serde(default)]
    harnesses: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    lanes: BTreeMap<String, Lane>,
    #[serde(default)]
    push_through: Vec<toml::Value>,
    repositories: Option<BTreeMap<String, toml::Value>>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RunSettings {
    #[serde(deserialize_with = "read_ceiling")]
    ceiling: usize,
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            ceiling: DEFAULT_CEILING,
        }
    }
}

fn read_ceiling<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<usize, D::Error> {
    let value = toml::Value::deserialize(deserializer)?;
    let integer = value
        .as_integer()
        .ok_or_else(|| serde::de::Error::custom("run.ceiling must be a non-negative integer"))?;
    usize::try_from(integer).map_err(|error| {
        serde::de::Error::custom(format_args!(
            "run.ceiling must be a non-negative integer: {error}"
        ))
    })
}

impl Settings {
    fn repository_origins(&self) -> Result<Option<BTreeMap<String, String>>, Error> {
        let Some(entries) = &self.repositories else {
            return Ok(None);
        };
        let mut origins = BTreeMap::new();
        let mut seen = BTreeMap::new();
        let mut problems = Vec::new();
        for (repository, origin) in entries {
            let key = repository.to_ascii_lowercase();
            if let Some(first) = seen.insert(key.clone(), repository) {
                problems.push(format!(
                    "repositories entry {repository:?} names the same repository as {first:?}"
                ));
            }
            match origin.as_str() {
                Some(origin) if has_inline_credentials(origin) => problems.push(format!(
                    "repositories entry {repository:?}: origin must not contain inline credentials"
                )),
                Some(origin) if absolute_or_remote(origin) => {
                    origins.insert(key, origin.to_owned());
                }
                _ => problems.push(format!(
                    "repositories entry {repository:?}: origin must be an absolute path or a network address"
                )),
            }
        }
        // The worker receives the entire map and its fallback in its process arguments.
        for (lane, settings) in &self.lanes {
            if settings
                .origin
                .as_deref()
                .is_some_and(has_inline_credentials)
            {
                problems.push(format!(
                    "lane {lane:?}: origin must not contain inline credentials"
                ));
            }
        }
        if problems.is_empty() {
            Ok(Some(origins))
        } else {
            Err(Error::Input(problems.join(". ")))
        }
    }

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
    toml::from_str(&text).map_err(|error: toml::de::Error| {
        // TOML's display includes the entire source line, which may contain an origin URL.
        let message = error.message();
        if message == "duplicate key"
            && let Some(key) = error.span().and_then(|span| text.get(span))
        {
            return Error::Input(format!("{}: {message} {key}", path.display()));
        }
        // Serde's type errors can quote the unexpected value even without the source line.
        if let Some(detail) = message.strip_prefix("invalid type: ") {
            let message = match detail.rsplit_once(", expected ") {
                Some((_, expected)) => format!("invalid type, expected {expected}"),
                None => "invalid type".to_owned(),
            };
            return Error::Input(format!("{}: {message}", path.display()));
        }
        Error::Input(format!("{}: {message}", path.display()))
    })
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

    pub(crate) fn start_gate(&self) -> Option<WorkerGate<'_>> {
        let ManualStart::Metered { until } = &self.start else {
            return None;
        };
        let account = account_for(self.profile.as_ref());
        let gate = Gate::read_for("cm work", account, self.profile_dir());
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
    repositories: Option<&'a BTreeMap<String, String>>,
    worktrees: &'a Path,
    attempt_roots: BTreeSet<&'a Path>,
    logs: &'a Path,
    profile: Option<Profile>,
    command: Vec<String>,
    direct: bool,
}

impl<'a> Ready<'a> {
    fn lane(config: &'a Config, lane: &str) -> Result<Self, Error> {
        let row = config.table.body.lanes.iter().find_map(|row| match row {
            types::LaneRow::ModelLane(row) if same(&row.lane.name, lane) => Some(row),
            _ => None,
        });
        let row = row.ok_or_else(|| Error::Input("no model row in the lane table".to_owned()))?;
        let kit = &row.kit;
        let repositories = config.repositories.as_ref();
        let settings = &config.runner;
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
                repositories,
                worktrees,
                attempt_roots: settings
                    .lanes
                    .values()
                    .filter_map(|lane| lane.worktrees.as_deref())
                    .filter(|root| !root.as_os_str().is_empty())
                    .collect(),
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

    #[allow(
        clippy::disallowed_methods,
        reason = "spawn-supervised will move the detached cm work launch"
    )]
    fn spawn(
        &self,
        epoch: &Id,
        lane: &str,
        card: &str,
        launch: &Id,
        clone: &Path,
        note: Option<&str>,
    ) -> Result<Launch, Error> {
        fs::create_dir_all(self.logs).map_err(|e| Error::io(self.logs, e))?;
        let status = setup::path(self.logs, launch);
        let status = std::path::absolute(&status).map_err(|e| Error::io(&status, e))?;
        if self.repositories.is_none()
            && let Err(error) = git::clone_into(clone, self.origin)
        {
            let outcome = Outcome::failed(Stage::BeforeClaim, &error);
            setup::publish(Some(&status), &outcome);
            return Ok(Launch::SetupFailed {
                at: SystemTime::now(),
                outcome,
            });
        }
        let log_path = log_path(self.logs, launch);
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| Error::io(&log_path, e))?;
        // The worker inherits the lock on its log until it exits. A new loop
        // process can tell whether the worker is still setting up after a restart.
        if let Err(error) = log.try_lock() {
            eprintln!("cm run: cannot track setup worker {launch}: {error}");
        }
        let stderr = log.try_clone().map_err(|e| Error::io(&log_path, e))?;
        let cm =
            std::env::current_exe().map_err(|e| Error::Input(format!("cannot find cm: {e}")))?;
        let tokens = tokens::root()?;
        let tokens = std::path::absolute(&tokens).map_err(|e| Error::io(&tokens, e))?;
        let mut command = tokio::process::Command::new(cm);
        command.args(["--epoch", epoch.as_str(), "work"]);
        if self.direct {
            command.arg("--direct");
        } else {
            for root in &self.attempt_roots {
                let path = std::path::absolute(root).map_err(|e| Error::io(root, e))?;
                command.arg("--attempts-in").arg(path);
            }
        }
        match self.repositories {
            Some(repositories) => {
                let origins = CloneOrigins {
                    fallback: self.origin.to_owned(),
                    repositories: repositories.clone(),
                };
                let arg = serde_json::to_string(&origins).map_err(|e| {
                    Error::Input(format!("could not pass clone origins to cm work: {e}"))
                })?;
                command.arg("--clone-origins").arg(arg);
            }
            None => {
                command.current_dir(clone);
            }
        }
        if let Some(note) = note {
            command.args(["--start-note", note]);
        }
        command
            .arg("--setup-status")
            .arg(&status)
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
        telemetry::runner_child(
            command.as_std_mut(),
            telemetry::Launch {
                id: Some(launch.as_str()),
                card: None,
                lane,
                account: Some(&self.account().to_string()),
            },
        );
        command.spawn().map_err(|e| Error::Tool {
            command: "cm work".to_owned(),
            why: e.to_string(),
        })?;
        // The loop watches setup only. Dropping the handle leaves the worker running.
        Ok(Launch::Worker)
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

fn has_inline_credentials(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if scheme.contains('/') {
        return false;
    }
    let scheme = scheme
        .rsplit("::")
        .next()
        .unwrap_or(scheme)
        .to_ascii_lowercase();
    let rest = match scheme.as_str() {
        "http" | "https" => rest.trim_start_matches('/'),
        _ => rest,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let Some((user, _)) = authority.rsplit_once('@') else {
        return false;
    };
    // HTTP can use a token as the username alone. Git's SSH transports use a login name.
    !matches!(scheme.as_str(), "ssh" | "git+ssh" | "ssh+git") || user.contains(':')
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

async fn confirm_start(
    epoch: &Id,
    lane: &str,
    launch: &Id,
    authorize: impl FnOnce() -> bool,
) -> Result<bool, Error> {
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
        return Ok(false);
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
    Ok(true)
}

fn launch_worker(
    ctx: &Ctx,
    epoch: &Id,
    plan: &PlannedLane<'_>,
    card: &str,
    launch: &Id,
    events: &[types::Logged],
) -> Result<Launch, Error> {
    let lane = plan.name;
    let ready = &plan.ready;
    let clone = ready.worktrees.join(launch.as_str());
    let clone = std::path::absolute(&clone).map_err(|e| Error::io(&clone, e))?;
    let warning = reviews::warning(card, events);
    let note = warning
        .as_ref()
        .filter(|warning| !warning.noted)
        .map(|warning| warning.line.as_str());
    let worker = ready.spawn(epoch, lane, card, launch, &clone, note)?;
    if let Launch::SetupFailed {
        outcome: Outcome::Failed { reason, .. },
        ..
    } = &worker
    {
        eprintln!("cm run: starts: {lane} launch={launch} card={card}: {reason}");
        return Ok(worker);
    }
    if let Some(warning) = warning {
        eprintln!("{}", warning.line);
    }
    let profile = ready.profile.as_ref().map(|profile| profile.name.as_str());
    let clone = clone.display().to_string();
    if let Err(error) = ctx.show(
        &serde_json::json!({"lane": lane, "launch": launch, "card": card, "profile": profile, "clone": clone}),
        || format!("lane={lane} launch={launch} card={card} profile={} clone={clone}", profile.unwrap_or("-")),
    ) {
        eprintln!("cm run: starts: {lane} launch={launch} card={card}: {error}");
    }
    Ok(worker)
}
