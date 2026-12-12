//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tracing::Instrument;

use super::gauge::{Account, Gate, Permission, ResetTime};
use super::{CEILING, Mode, fault_on, observe_pass, stamp, wanted};
use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::tokens;
use crate::work;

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
                tracing::info!("interrupt received");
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
        observe_pass(async {
            match tokens::read_key(key).and_then(|key| tokens::renew(&key, epoch, 6 * 3600)) {
                Ok(files) => tracing::debug!(renewed = files.len(), "renewal checked"),
                Err(error) => tracing::warn!(reason = %error.log_reason(), "renewal failed"),
            }
            if interrupt.wait(Duration::ZERO).await {
                return Ok(());
            }
            let config = Config::read(lanes, settings);
            if interrupt.wait(Duration::ZERO).await {
                return Ok(());
            }
            super::pass(
                ctx,
                epoch,
                Mode::Loop(Pass {
                    config,
                    interrupt: &mut interrupt,
                }),
            )
            .await
        })
        .await?;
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

impl Config {
    fn read(lanes: &Path, settings: &Path) -> Option<Self> {
        let table = read_lanes(lanes).inspect_err(|error| {
            tracing::warn!(path = ?lanes, reason = ?error.to_string(), "lane table could not be read");
        });
        let runner = read_settings(settings).inspect_err(|error| {
            tracing::warn!(path = ?settings, reason = ?error.to_string(), "runner settings could not be read");
        });
        let (table, runner) = (table.ok()?, runner.ok()?);
        let push_through = runner.push_through(&table).inspect_err(|error| {
            tracing::warn!(path = ?settings, reason = ?error.to_string(), "runner settings refused");
        }).ok()?;
        Some(Self {
            table,
            runner,
            push_through,
        })
    }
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
        events: &[types::Logged],
        now: u64,
    ) {
        let paused = paused_lanes(epoch, lanes, events).await;
        if self.interrupt.wait(Duration::ZERO).await {
            return;
        }
        let mut planned = Vec::new();
        for row in lanes {
            let Some(starts) = wanted(row, Some(events), now) else {
                continue;
            };
            let lane = row.lane.as_str();
            if row.capacity_left == Some(0)
                && paused.iter().any(|row| row.paused && same(&row.lane, lane))
            {
                tracing::info!(
                    lane,
                    held = row.claimable.len(),
                    reason = "lane paused by a fault",
                    "starts held"
                );
            } else if starts.capacity_held != 0 {
                tracing::info!(
                    lane,
                    held = starts.capacity_held,
                    capacity_left = row.capacity_left,
                    reason = "capacity",
                    "starts held"
                );
            }
            if starts.pending != 0 {
                tracing::info!(
                    lane,
                    held = starts.pending,
                    reason = "starts already pending",
                    "starts held"
                );
            }
            if let Some(hold) = starts.hourly_hold {
                tracing::info!(lane, held = hold.count, ceiling = CEILING, recent_starts = hold.recent,
                    frees_at = %stamp(hold.frees_at), planned_starts = starts.cards.len(),
                    estimated = hold.recent == 0,
                    reason = "hourly ceiling", "starts held");
            }
            let cards = starts.cards;
            if cards.is_empty() {
                if row.claimable.is_empty() {
                    tracing::debug!(lane, "no claimable cards");
                }
                continue;
            }
            let Some(config) = &self.config else {
                tracing::info!(
                    lane,
                    held = cards.len(),
                    reason = "runner configuration unavailable",
                    "starts held"
                );
                continue;
            };
            let ready = match Ready::lane(&config.table, &config.runner, lane) {
                Ok(ready) => ready,
                Err(error) => {
                    tracing::info!(lane, held = cards.len(), reason = ?error.to_string(), "starts held");
                    continue;
                }
            };
            planned.push(PlannedLane {
                name: lane,
                cards,
                ready,
            });
        }

        let Some(config) = &self.config else {
            return;
        };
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

        let pass_span = tracing::Span::current();
        for (index, plan) in planned.iter().enumerate() {
            let PlannedLane {
                name: lane,
                cards,
                ready,
            } = plan;
            let account = ready.account();
            let Some(gauge) = gauges.get_mut(&account) else {
                tracing::info!(
                    account = account.to_string(),
                    lane,
                    reason = "no weekly gauge",
                    "starts held"
                );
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
                        tracing::warn!(lane, card, account = account.to_string(), reason = %error, "could not generate launch ID");
                        break;
                    }
                };
                let mut permission = || {
                    let held_lanes = planned[index..]
                        .iter()
                        .filter(|candidate| candidate.ready.account() == account)
                        .map(|candidate| candidate.name);
                    gauge.permission(account, until, tokens::now(), held_lanes, &pass_span)
                };
                if matches!(permission(), Permission::Hold) {
                    break;
                }

                let mut pushed_through = None;
                let scope = tracing::info_span!("start", lane, card, %launch, account = account.to_string());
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
                .instrument(scope.clone())
                .await;
                scope.in_scope(|| {
                    if let Err(error) = started {
                        error.log();
                    }
                    if let Some(until) = pushed_through {
                        gauge.announce(until);
                    }
                });
                if gauge.held() {
                    break;
                }
            }
        }
    }
}

/// Demand gives capacity but does not distinguish a paused lane from a full one.
/// Check the current pause flags only when a recorded fault could explain zero capacity.
async fn paused_lanes(
    epoch: &Id,
    lanes: &[types::LaneDemand],
    events: &[types::Logged],
) -> Vec<types::LaneLine> {
    if !lanes.iter().any(|row| {
        row.capacity_left == Some(0) && events.iter().rev().any(|event| fault_on(event, &row.lane))
    }) {
        return Vec::new();
    }
    let read = async { call!(with(epoch, "read")?, get_board, epoch.as_str()) };
    match read.await {
        Ok(board) => board.lanes,
        Err(error) => {
            tracing::warn!(reason = %error.log_reason(), "could not check for paused lanes");
            Vec::new()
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

fn read_lanes(path: &Path) -> Result<crate::lanes::Lanes, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    crate::lanes::parse(&text, &path.display().to_string())
}

fn read_settings(path: &Path) -> Result<Settings, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    toml::from_str(&text).map_err(|e| {
        // The error's formatted excerpt can contain a harness argument.
        Error::Input(format!(
            "invalid TOML settings at byte range {:?}",
            e.span()
        ))
    })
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

    fn clone_for(&self, launch: &Id) -> Result<PathBuf, StartError> {
        let io = |path: &Path, error| StartError::Clone(Error::io(path, error));
        let clone = self.worktrees.join(launch.as_str());
        let clone = std::path::absolute(&clone).map_err(|e| io(&clone, e))?;
        fs::create_dir_all(self.worktrees).map_err(|e| io(self.worktrees, e))?;
        let mut git = git::command(self.worktrees);
        let status = git
            // Ctrl-C on the loop must let a confirmed start finish cloning.
            .process_group(0)
            // Use Git's transport for local paths too, so attempts share no objects on disk.
            .args(["clone", "--no-local", "--"])
            .arg(self.origin)
            .arg(&clone)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|e| io(&clone, e))?;
        if !status.success() {
            return Err(StartError::CloneExited(status));
        }
        Ok(clone)
    }

    fn spawn(
        &self,
        epoch: &Id,
        lane: &str,
        card: &str,
        launch: &Id,
        clone: &Path,
    ) -> Result<(), Error> {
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
        let mut command = tokio::process::Command::new(&cm);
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
            .env(work::ACCOUNT_ENV, self.account().to_string())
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
        let child = command.spawn().map_err(|e| Error::io(&cm, e))?;
        tracing::info!(pid = child.id(), log_path = ?log_path, "worker launched");
        drop(child);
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
) -> Result<(), StartError> {
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let mut authorize = Some(authorize);
    let started = api::retry(
        || {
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
        },
        |error, wait| tracing::info!(reason = %error.log_reason(), retry_in_s = wait.as_secs(), "retrying start"),
    )
    .await
    .map_err(StartError::Record)?;
    let Some(started) = started else {
        return Ok(());
    };
    let launch_matches = same(&started.launch, launch.as_str());
    let lane_matches = same(&started.lane, lane);
    if !launch_matches || !lane_matches {
        return Err(StartError::MismatchedReceipt {
            launch_matches,
            lane_matches,
        });
    }
    tracing::info!("card start recorded");
    let clone = ready.clone_for(launch)?;
    ready
        .spawn(epoch, lane, card, launch, &clone)
        .map_err(StartError::Spawn)?;
    let profile = ready.profile.as_ref().map(|profile| profile.name);
    let clone = clone.display().to_string();
    ctx.show(
        &serde_json::json!({"lane": lane, "launch": launch, "card": card, "profile": profile, "clone": clone}),
        || format!("lane={lane} launch={launch} card={card} profile={} clone={clone}", profile.unwrap_or("-")),
    ).map_err(StartError::Output)
}

enum StartError {
    Record(Error),
    MismatchedReceipt {
        launch_matches: bool,
        lane_matches: bool,
    },
    Clone(Error),
    CloneExited(ExitStatus),
    Spawn(Error),
    Output(Error),
}

impl StartError {
    fn log(&self) {
        let (stage, error) = match self {
            Self::Record(error) => ("record start", error),
            Self::MismatchedReceipt {
                launch_matches,
                lane_matches,
            } => {
                return tracing::info!(
                    stage = "record start",
                    launch_matches,
                    lane_matches,
                    reason = "start receipt identifiers did not match",
                    "start failed"
                );
            }
            Self::Clone(error) => ("git clone", error),
            Self::CloneExited(status) => {
                return tracing::info!(
                    stage = "git clone", reason = %status, "start failed"
                );
            }
            Self::Spawn(error) => ("launch cm work", error),
            Self::Output(error) => ("write launch output", error),
        };
        tracing::info!(stage, reason = %error.log_reason(), "start failed");
    }
}
