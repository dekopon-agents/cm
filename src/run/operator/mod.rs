//! An operator is a service in its own right. Only the API connects its
//! controls to the machine. Only Claude sees the conversation.
mod service;
mod terminal;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::Duration;

use serde::Deserialize;

use crate::api::{
    self,
    types::{
        OperatorAction as Action, OperatorChange, OperatorEvent as Event, OperatorLogin as Login,
        OperatorReport as Report, OperatorState as State, OperatorView as View,
    },
};
use crate::plan::{call, with};
use crate::{Ctx, Error, Id};

#[derive(clap::Subcommand)]
pub(crate) enum Command {
    /// Supervise each configured chat until interrupted (supervisor token).
    #[command(after_help = "Example: cm operator run --settings settings.toml")]
    Run {
        /// The loop's local settings file, including [operator.<name>].
        #[arg(long, value_name = "FILE")]
        settings: PathBuf,
    },
    /// Show wanted and last observed state, profiles and Remote Control links (read token).
    List,
    /// Start if needed and wait up to 25 seconds for a link (operate and read tokens).
    Start(Choice),
    /// Request shutdown. Check list for completion after cleanup (operate token).
    Stop { name: Id },
    /// Resume the saved chat, or start a new one when changing profiles (operate token).
    Restart(Choice),
    /// Start a new chat with the configured instructions (operate token).
    Fresh(Choice),
    /// Show up to 50 supervisor events, oldest first (read token).
    Log { name: Id },
}

#[derive(clap::Args)]
pub(crate) struct Choice {
    name: Id,
    /// Local profile label. Defaults to the previous choice, initially the first configured.
    #[arg(long)]
    profile: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    directory: PathBuf,
    instructions: PathBuf,
    permission_mode: String,
    model: String,
    effort: String,
    profiles: Vec<Profile>,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    label: String,
    account: String,
    config_dir: PathBuf,
}

fn label(name: &str) -> bool {
    name.len() <= 24
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !name.starts_with("sk-")
}

impl Settings {
    pub(super) fn accounts(&self) -> impl Iterator<Item = (&std::path::Path, &str)> {
        self.profiles
            .iter()
            .map(|p| (p.config_dir.as_path(), p.account.as_str()))
    }

    pub(super) fn validate(&self, name: &str, errors: &mut Vec<String>) {
        if !label(name) {
            errors.push("use an operator name of up to 24 lowercase letters, digits or hyphens starting with a letter, excluding sk-".into());
        }
        if !self.directory.is_absolute() || !self.instructions.is_absolute() {
            errors.push("operator directory and instructions must be absolute paths".into());
        }
        if [&self.permission_mode, &self.model, &self.effort]
            .iter()
            .any(|s| s.trim().is_empty() || s.starts_with('-'))
        {
            errors.push("give operator permission_mode, model and effort values".into());
        }
        if !(1..=16).contains(&self.profiles.len()) {
            errors.push("list 1 to 16 operator profiles in default order".into());
        }
        let mut labels = BTreeSet::new();
        for (i, p) in self.profiles.iter().enumerate() {
            if !label(&p.label) || !labels.insert(&p.label) {
                errors.push(format!("operator profile {} needs a distinct label of up to 24 lowercase letters, digits or hyphens starting with a letter, excluding sk-", i+1));
            }
            if !p.config_dir.is_absolute() {
                errors.push(format!(
                    "operator profile {} needs an absolute config_dir",
                    i + 1
                ));
            }
            if !matches!(
                super::Account::parse(&p.account),
                Ok(super::Account::Claude(_))
            ) {
                errors.push(format!(
                    "operator profile {} needs account claude:<profile>",
                    i + 1
                ));
            }
        }
    }
}

fn describe(view: &View) -> String {
    let want = &view.wanted;
    let mut line = format!(
        "{} wants {} on {} (restart {}, fresh {})",
        view.name,
        if want.running { "running" } else { "stopped" },
        want.profile,
        want.restarts,
        want.fresh
    );
    if let Some(at) = view.last_heard {
        line.push_str(&format!(", last heard {at}"));
    }
    if let Some(seen) = &view.seen {
        line.push_str(&format!(
            ", seen {} on {} ({}s up, {} restarts), profiles {}",
            seen.state,
            seen.profile,
            seen.uptime_seconds,
            seen.restarts,
            seen.profiles.join(", ")
        ));
        if let Some(reason) = seen.last_restart_reason {
            line.push_str(&format!(", {reason}"));
        }
        match seen.log.last().map(|line| line.event) {
            Some(Event::Stopping) => line.push_str(", stopping"),
            Some(Event::RetryLimit) => {
                line.push_str(", retry limit reached (use cm operator restart)")
            }
            Some(Event::RetryScheduled) => line.push_str(", retry scheduled"),
            Some(Event::LaunchFailed) => {
                line.push_str(" (see the service for the cause and how to recover)")
            }
            _ => {}
        }
        if let Some(reset) = seen.five_hour.as_ref().and_then(|w| w.resets_at) {
            line.push_str(&format!(", five-hour reset {reset}"));
        }
        if let Some(reset) = seen.weekly.as_ref().and_then(|w| w.resets_at) {
            line.push_str(&format!(", weekly reset {reset}"));
        }
        if let Some(login @ (Login::SignInRequired | Login::ApprovalRequired)) = seen.login {
            line.push_str(&format!(
                ", {login} (see the service for the local repair command)"
            ));
        }
        if let Some(link) = &seen.link {
            line.push_str(&format!("\n{link}"));
        } else if want.running {
            line.push_str(", Remote Control link pending or disconnected");
        }
    } else {
        line.push_str(&format!(
            ", {}",
            view.notice.as_deref().unwrap_or("no machine report")
        ));
    }
    line
}

// A change response can contain the previous report. A show also carries
// request times, so suppress links from before a same-profile fresh/restart.
fn current(view: &mut View, changed: bool) -> bool {
    let Some(seen) = &mut view.seen else {
        return false;
    };
    if changed
        || !view.wanted.running
        || seen.profile != view.wanted.profile
        || seen.state != State::Running
        || matches!(
            seen.login,
            Some(Login::ApprovalRequired | Login::SignInRequired)
        )
        || view
            .history
            .iter()
            .find(|r| matches!(r.action, Action::Fresh | Action::Restart))
            .is_some_and(|request| {
                if request.at != seen.since {
                    return request.at > seen.since;
                }
                // API timestamps are whole seconds. A transition in the
                // same second cannot vouch for two different requests.
                let expected = if request.action == Action::Fresh {
                    Event::FreshRequested
                } else {
                    Event::RestartRequested
                };
                let requested = view
                    .history
                    .iter()
                    .filter(|r| r.at == request.at && r.action == request.action)
                    .count();
                let observed = seen
                    .log
                    .iter()
                    .filter(|line| {
                        line.at == request.at
                            && (line.event == expected || line.event == Event::ProfileChanged)
                    })
                    .count();
                observed < requested
            })
        || !seen.link.as_deref().is_some_and(terminal::valid_link)
    {
        seen.link = None;
    }
    seen.link.is_some()
}

async fn show(epoch: &Id, name: &str) -> Result<View, Error> {
    let client = with(epoch, "read")?;
    call!(client, get_operator, name)
}

pub(crate) async fn run(ctx: &Ctx, command: Command) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let (action, choice) = match command {
        Command::Run { settings } => return service::run(epoch, &settings).await,
        Command::List => {
            let client = with(epoch, "read")?;
            let mut list = call!(client, list_operators)?;
            for view in &mut list.operators {
                if current(view, false) && (view.wanted.fresh != 0 || view.wanted.restarts != 0) {
                    *view = show(epoch, &view.name).await?;
                    current(view, false);
                }
            }
            return ctx.show(&list, || {
                list.operators
                    .iter()
                    .map(describe)
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Command::Log { name } => {
            let view = show(epoch, name.as_str()).await?;
            let Some(seen) = &view.seen else {
                return ctx.show(&view.notice, || describe(&view));
            };
            let log = &seen.log[seen.log.len().saturating_sub(50)..];
            return ctx.show(&log, || {
                log.iter()
                    .map(|line| {
                        format!(
                            "{} {}{}",
                            line.at,
                            line.event,
                            line.exit_code
                                .map_or(String::new(), |code| format!(" (exit {code})"))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
        Command::Start(choice) => (Action::Start, choice),
        Command::Stop { name } => (
            Action::Stop,
            Choice {
                name,
                profile: None,
            },
        ),
        Command::Restart(choice) => (Action::Restart, choice),
        Command::Fresh(choice) => (Action::Fresh, choice),
    };
    let client = with(epoch, "operate")?;
    let name = choice.name.as_str();
    let body = OperatorChange {
        action,
        profile: choice.profile,
    };
    let mut result = call!(client, change_operator, name, &body)?;
    let view = &mut result.operator;
    let mut linked = current(view, result.changed);
    if action == Action::Start && (!linked || view.wanted.fresh != 0 || view.wanted.restarts != 0) {
        view.seen.iter_mut().for_each(|s| s.link = None);
        let wait = async {
            loop {
                *view = show(epoch, name).await?;
                if current(view, false)
                    || !view.wanted.running
                    || view.seen.as_ref().is_some_and(|s| {
                        s.profile == view.wanted.profile && s.state == State::Failing
                    })
                {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Ok::<_, Error>(())
        };
        match tokio::time::timeout(Duration::from_secs(25), wait).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => eprintln!("cm operator: request returned, checking the link failed: {e}"),
            Err(e) => tracing::debug!(%e,"still waiting for Remote Control"),
        }
        linked = current(view, false);
    }
    let status = describe(view);
    ctx.show(&result, || {
        let change = if result.changed {
            "request accepted"
        } else {
            "unchanged (use cm operator restart to switch profiles)"
        };
        let check = if linked {
            ""
        } else {
            "\nCheck again with cm operator list"
        };
        format!("{change}\n{status}{check}")
    })
}
