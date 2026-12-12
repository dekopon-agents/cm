//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::signal::unix::{Signal, SignalKind, signal};

use super::gauge::{Account, Gate, Permission, ResetTime};
use super::{Mode, reviews, wanted};
use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::spawn::{Class, Mode as SpawnMode};
use crate::telemetry::{self, Launch, Span};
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
        events: &[types::Logged],
        now: u64,
    ) {
        let Some(config) = &self.config else {
            return;
        };
        let mut planned = Vec::new();
        for row in lanes {
            let Some(cards) = wanted(row, Some(events), now).filter(|cards| !cards.is_empty())
            else {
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
                    plan,
                    card,
                    &launch,
                    events,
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
    toml::from_str(&text).map_err(|e| Error::Input(format!("{}: {e}", path.display())))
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
    ) -> Result<(), Error> {
        fs::create_dir_all(self.worktrees).map_err(|e| Error::io(self.worktrees, e))?;
        let shown = format!("git clone into {}", clone.display());
        // Run's separate group lets a confirmed start finish cloning on Ctrl-C.
        let output = git::clone_command(self.worktrees)
            .arg(self.origin)
            .arg(clone)
            .start(&shown, SpawnMode::run(Class::Network))?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr);
            return Err(Error::Tool {
                command: shown,
                why: format!("{}: {}", output.status, why.trim()),
            });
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
        if let Some(note) = note {
            command.args(["--start-note", note]);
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
        telemetry::runner_child(
            command.as_std_mut(),
            Launch {
                id: Some(launch.as_str()),
                card: Some(card),
                lane,
                account: Some(&self.account().to_string()),
            },
        );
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
    plan: &PlannedLane<'_>,
    card: &str,
    launch: &Id,
    events: &[types::Logged],
    authorize: impl FnOnce() -> bool,
) -> Result<(), Error> {
    let lane = plan.name;
    let ready = &plan.ready;
    let account = ready.account().to_string();
    let trace = Span::new(
        "cm.start",
        Some(Launch {
            id: Some(launch.as_str()),
            card: Some(card),
            lane,
            account: Some(&account),
        }),
    );
    trace
        .result(async {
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
                trace.outcome("authorization_expired");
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
            let warning = reviews::warning(card, events);
            let note = warning
                .as_ref()
                .filter(|warning| !warning.noted)
                .map(|warning| warning.line.as_str());
            ready.spawn(epoch, lane, card, launch, &clone, note)?;
            if let Some(warning) = warning {
                eprintln!("{}", warning.line);
            }
            let profile = ready.profile.as_ref().map(|profile| profile.name);
            let clone = clone.display().to_string();
            let row = serde_json::json!({
                "lane": lane, "launch": launch, "card": card, "profile": profile, "clone": clone
            });
            ctx.show(&row, || {
                let profile = profile.unwrap_or("-");
                format!("lane={lane} launch={launch} card={card} profile={profile} clone={clone}")
            })
        })
        .await
}
