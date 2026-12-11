//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::signal::unix::{Signal, SignalKind, signal};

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
        let table = read_lanes(lanes).map_err(|error| eprintln!("cm run: lanes: {error}"));
        let settings =
            read_settings(settings).map_err(|error| eprintln!("cm run: settings: {error}"));
        if interrupt.wait(Duration::ZERO).await {
            break;
        }
        let pass = Pass {
            config: table.ok().zip(settings.ok()),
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
    config: Option<(crate::lanes::Lanes, Settings)>,
    interrupt: &'a mut Interrupt,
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
        let Some((table, settings)) = &self.config else {
            return;
        };
        for row in lanes {
            let Some(cards) = wanted(row, events, now).filter(|cards| !cards.is_empty()) else {
                continue;
            };
            if self.interrupt.wait(Duration::ZERO).await {
                return;
            }
            let lane = row.lane.as_str();
            let ready = match Ready::lane(table, settings, lane) {
                Ok(ready) => ready,
                Err(error) => {
                    eprintln!("cm run: starts: {lane}: {error}");
                    continue;
                }
            };
            for card in cards {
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
                if let Err(error) = start(ctx, epoch, lane, card, &launch, &ready).await {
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

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lane {
    checkout: Option<PathBuf>,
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
        if name.is_empty() || name.eq_ignore_ascii_case("memory") || name.contains('/') {
            return Err(Error::Input(format!("refused Claude profile {name:?}")));
        }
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

/// The effective origin, with local paths resolved from the lane checkout.
struct Origin(git::OriginUrls);

impl Origin {
    fn read(checkout: &Path) -> Result<Self, Error> {
        let urls = git::origin_urls(checkout, git::command(checkout))?;
        let relative = |url: &str| {
            // Git treats a colon before the first slash as a scheme, remote helper
            // or scp-style address. A path can contain colons after its first slash.
            !Path::new(url).is_absolute() && !url.split('/').next().is_some_and(|s| s.contains(':'))
        };
        let root = std::path::absolute(checkout).map_err(|e| Error::io(checkout, e))?;
        let rebase = |url: String| {
            if relative(&url) {
                let absolute = root.join(url);
                absolute
                    .into_os_string()
                    .into_string()
                    .map_err(|path| Error::Input(format!("origin path {path:?} is not UTF-8")))
            } else {
                Ok(url)
            }
        };
        Ok(Self(git::OriginUrls {
            fetch: rebase(urls.fetch)?,
            push: urls
                .push
                .into_iter()
                .map(rebase)
                .collect::<Result<_, _>>()?,
        }))
    }

    fn set(
        &self,
        command: &mut tokio::process::Command,
        worktree: &Path,
        launch: &Id,
    ) -> Result<(), Error> {
        // This is part of a confirmed start. Like worktree add, these Git
        // commands have to finish even if the loop receives Ctrl-C.
        let git = || {
            let mut git = git::command(worktree);
            git.process_group(0);
            git
        };
        let git_dir = git::text_from(
            worktree,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
            git(),
        )?;
        // Match the exact Git directory, even with a glob character in its name.
        // The condition excludes other repositories, including nested submodules.
        let mut condition = String::new();
        for ch in git_dir.chars() {
            if matches!(ch, '[' | ']' | '?' | '*' | '\\') {
                condition.push('\\');
            }
            condition.push(ch);
        }
        // Git reads these as -c options, after GIT_CONFIG_COUNT. Append to any
        // inherited options so the checkout's effective origin wins in this tree.
        let mut parameters = std::env::var_os("GIT_CONFIG_PARAMETERS").unwrap_or_default();
        let quote = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
        let mut config = |key: &str, value: &str| {
            // Git parses its own single-quoted format. No shell reads this string.
            if !parameters.is_empty() {
                parameters.push(" ");
            }
            parameters.push(format!("{}={}", quote(key), quote(value)));
        };
        let config_path = format!("{git_dir}/cm-loop-origin");
        config(&format!("includeIf.gitdir:{condition}.path"), &config_path);
        let mut local = "[remote \"origin\"]\n".to_owned();
        for (key, urls) in [
            ("url", std::slice::from_ref(&self.0.fetch)),
            ("pushurl", self.0.push.as_slice()),
        ] {
            local.push_str(&format!("\t{key} =\n"));
            for (i, url) in urls.iter().enumerate() {
                // Store only placeholders on disk. Git applies one rewrite to them
                // using the resolved URLs, which stay in the worker's environment.
                let name = format!("cm-origin-{launch}-{key}-{i}");
                local.push_str(&format!("\t{key} = {name}\n"));
                config(&format!("url.{url}.insteadOf"), &name);
            }
        }
        fs::write(&config_path, local).map_err(|e| Error::io(Path::new(&config_path), e))?;
        // Older Git can keep earlier remote URLs when asked to clear them.
        // Check what the worker will use before letting it fetch or push.
        let mut scoped = git();
        scoped.env("GIT_CONFIG_PARAMETERS", &parameters);
        if git::origin_urls(worktree, scoped)? != self.0 {
            return Err(Error::Input(
                "Git did not apply the checkout's origin URLs to the worker worktree".to_owned(),
            ));
        }
        command.env("GIT_CONFIG_PARAMETERS", parameters);
        Ok(())
    }
}

struct Ready<'a> {
    checkout: &'a Path,
    worktrees: &'a Path,
    logs: &'a Path,
    profile: Option<Profile<'a>>,
    origin: Origin,
    command: Vec<String>,
}

impl<'a> Ready<'a> {
    fn lane(
        table: &crate::lanes::Lanes,
        settings: &'a Settings,
        lane: &str,
    ) -> Result<Self, Error> {
        let kit = table.body.lanes.iter().find_map(|row| match row {
            types::LaneRow::ModelLane(row) if same(&row.lane.name, lane) => Some(&row.kit),
            _ => None,
        });
        let kit = kit.ok_or_else(|| Error::Input("no model row in the lane table".to_owned()))?;
        let config = settings
            .lanes
            .iter()
            .find_map(|(name, config)| same(name, lane).then_some(config));
        let command = settings
            .harnesses
            .get(&kit.harness)
            .filter(|args| args.first().is_some_and(|program| !program.is_empty()));
        let checkout = config
            .and_then(|c| c.checkout.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let worktrees = config
            .and_then(|c| c.worktrees.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let logs = config
            .and_then(|c| c.logs.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let profile = config.and_then(|c| c.profile.as_deref());
        let needs_profile = matches!(kit.harness.as_str(), "claude-cli" | "claude-print");
        let missing_profile = needs_profile && profile.is_none();
        let (Some(command), Some(checkout), Some(worktrees), Some(logs), false) =
            (command, checkout, worktrees, logs, missing_profile)
        else {
            let missing = [
                command
                    .is_none()
                    .then(|| format!("harness {} has no command in settings", kit.harness)),
                checkout
                    .is_none()
                    .then(|| "no checkout in settings".to_owned()),
                worktrees
                    .is_none()
                    .then(|| "no worktrees in settings".to_owned()),
                logs.is_none().then(|| "no logs in settings".to_owned()),
                missing_profile.then(|| "no Claude profile in settings".to_owned()),
            ];
            return Err(Error::Input(
                missing.into_iter().flatten().collect::<Vec<_>>().join(", "),
            ));
        };
        git::top(checkout)?;
        let origin = Origin::read(checkout)?;
        let profile = profile.map(Profile::read).transpose()?;
        let command = command.iter().map(|arg| fill(arg, kit)).collect();
        Ok(Self {
            checkout,
            worktrees,
            logs,
            profile,
            origin,
            command,
        })
    }

    fn spawn(
        &self,
        epoch: &Id,
        lane: &str,
        card: &str,
        launch: &Id,
        worktree: &Path,
    ) -> Result<(), Error> {
        fs::create_dir_all(self.worktrees).map_err(|e| Error::io(self.worktrees, e))?;
        let mut git = git::command(self.checkout);
        let failed = |why| Error::Tool {
            command: format!("git worktree add --detach {}", worktree.display()),
            why,
        };
        let output = git
            // Ctrl-C on the loop must let even a just-confirmed worktree finish.
            .process_group(0)
            .args(["worktree", "add", "--detach", "--"])
            .arg(worktree)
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
        command
            .args(["--epoch", epoch.as_str(), "work", "--worktree"])
            .arg(worktree)
            .args([
                "--lane",
                lane,
                "--launch",
                launch.as_str(),
                "--card",
                card,
                "--loop-worktree",
                "--",
            ])
            .args(&self.command)
            .current_dir(worktree)
            .env("CM_TOKEN_DIR", tokens)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr))
            .process_group(0);
        if let Some(profile) = &self.profile {
            command.env("CLAUDE_CONFIG_DIR", &profile.path);
        } else {
            command.env_remove("CLAUDE_CONFIG_DIR");
        }
        self.origin.set(&mut command, worktree, launch)?;
        // Dropping Tokio's child handle leaves the process running and lets the runtime
        // reap it if it exits while the loop is still alive. No task waits for a worker.
        drop(command.spawn().map_err(|e| Error::Tool {
            command: "cm work".to_owned(),
            why: e.to_string(),
        })?);
        Ok(())
    }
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
) -> Result<(), Error> {
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let started = api::patiently(|| {
        let run = with(epoch, "run")?;
        let body = &body;
        Ok(async move { call!(run, record_start, epoch.as_str(), lane, body) })
    })
    .await?;
    if !same(&started.launch, launch.as_str()) || !same(&started.lane, lane) {
        return Err(Error::BadReply {
            operation: "record_start",
            why: format!(
                "confirmed launch {} on lane {}, expected {launch} on {lane}",
                started.launch, started.lane
            ),
        });
    }
    let worktree = ready.worktrees.join(launch.as_str());
    let worktree = std::path::absolute(&worktree).map_err(|e| Error::io(&worktree, e))?;
    ready.spawn(epoch, lane, card, launch, &worktree)?;
    let profile = ready.profile.as_ref().map(|profile| profile.name);
    let worktree = worktree.display().to_string();
    ctx.show(
        &serde_json::json!({"lane": lane, "launch": launch, "card": card, "profile": profile, "worktree": worktree}),
        || format!("lane={lane} launch={launch} card={card} profile={} worktree={worktree}", profile.unwrap_or("-")),
    )
}
