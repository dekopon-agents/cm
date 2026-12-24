//! The subscriptions the API keeps usage for: registering one or changing its reserves,
//! listing them, and having the API read an account's login again.

use std::fmt;
use std::time::Duration;

use serde::Serialize;

use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::line::utc;
use crate::plan::{call, with};
use crate::tokens::{Token, now};

/// The API reads the item, refreshes the login and saves the new one before it answers a
/// reload. Its own limits on the three come to more than the minute other calls are given.
const RELOAD_LIMIT: Duration = Duration::from_secs(120);

#[derive(clap::Subcommand)]
pub enum Command {
    /// Subscription accounts: register one, change its reserves, or list them all.
    #[command(subcommand)]
    Account(AccountCommand),
    /// The logins the API reads usage with.
    #[command(subcommand)]
    Credential(CredentialCommand),
}

#[derive(clap::Subcommand)]
pub enum AccountCommand {
    /// Register a subscription account, or change the reserves of a registered one (admin token).
    ///
    /// A reserve is the percent of a usage window kept back from cm's own work. A window you
    /// don't name keeps the reserve it has. A new account starts with 0 for five hours, and for
    /// the week with 10 (Claude) or 5 (Codex). Prints the account as `cm quota account list`
    /// does. It makes no call to the vendor: a new account can read `vault_unreachable
    /// (pending)` until `cm quota credential reload`.
    #[command(after_help = "Examples:\n  \
cm quota account add claude:example --provider anthropic-subscription --reserve five-hour=5 --reserve weekly=20 --reason \"keep a fifth of the week\"\n  \
cm quota account add codex --provider openai-chatgpt-subscription --reason \"a new subscription\"")]
    Add {
        /// codex or claude:<profile>.
        account: String,
        /// anthropic-subscription for claude:<profile>, openai-chatgpt-subscription for codex.
        #[arg(long, value_name = "KIND")]
        provider: String,
        /// The percent to keep back, from 0 to 100, of five-hour or weekly. Each at most once.
        #[arg(long = "reserve", value_name = "WINDOW=PERCENT")]
        reserves: Vec<String>,
        /// Why, for the account's record.
        #[arg(long)]
        reason: String,
    },
    /// Every account: its login's state, its two reserves, and its latest usage reading with
    /// that reading's age (read token). Asks no vendor for a new one.
    #[command(after_help = "Example:\n  cm quota account list")]
    List,
}

#[derive(clap::Subcommand)]
pub enum CredentialCommand {
    /// Have the API read an account's login from 1Password again and refresh it (admin token).
    ///
    /// Run it after `cm auth login <account>`, or after emptying the item to take the login
    /// away. Prints the login's state and the first 8 hex digits of its SHA-256, the same ones
    /// `cm auth login` printed when the API read that login. It can take two minutes, and each
    /// run spends 1Password calls and a refresh at the vendor.
    #[command(
        after_help = "Example:\n  cm quota credential reload claude:example --reason \"a new login\""
    )]
    Reload {
        /// A registered account: codex or claude:<profile>.
        account: String,
        /// Why, for the account's record.
        #[arg(long)]
        reason: String,
    },
}

pub async fn run(ctx: &Ctx, command: Command) -> Result<(), Error> {
    match command {
        Command::Account(AccountCommand::Add {
            account,
            provider,
            reserves,
            reason,
        }) => {
            let body = types::QuotaAccountBody {
                account,
                provider,
                reserves: read_reserves(&reserves).map_err(Error::Reserves)?,
                reason,
            };
            add(ctx, &body).await
        }
        Command::Account(AccountCommand::List) => list(ctx).await,
        Command::Credential(CredentialCommand::Reload { account, reason }) => {
            reload(ctx, &types::QuotaReloadBody { account, reason }).await
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Window {
    FiveHour,
    Weekly,
}

impl fmt::Display for Window {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FiveHour => "five-hour",
            Self::Weekly => "weekly",
        })
    }
}

/// What is wrong with one `--reserve`.
#[derive(Debug)]
pub enum ReserveProblem {
    /// It has no `=`.
    Shape(String),
    Window(String),
    Percent {
        window: Window,
        given: String,
    },
    Twice(Window),
}

impl fmt::Display for ReserveProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shape(given) => write!(
                f,
                "--reserve {given:?} is not <window>=<percent>, such as weekly=10"
            ),
            Self::Window(given) => write!(
                f,
                "--reserve names the window {given:?}: use five-hour or weekly"
            ),
            Self::Percent { window, given } => write!(
                f,
                "--reserve {window}={given}: the percent is a number from 0 to 100"
            ),
            Self::Twice(window) => write!(f, "--reserve names {window} twice: give it once"),
        }
    }
}

/// The reserves given, `None` for none, or every problem in them.
fn read_reserves(given: &[String]) -> Result<Option<types::ReserveBody>, Vec<ReserveProblem>> {
    let mut body = types::ReserveBody::default();
    let mut named = (false, false);
    let mut problems = Vec::new();
    for text in given {
        let Some((window, percent)) = text.split_once('=') else {
            problems.push(ReserveProblem::Shape(text.clone()));
            continue;
        };
        let (window, seen, kept) = match window {
            "five-hour" => (Window::FiveHour, &mut named.0, &mut body.five_hour),
            "weekly" => (Window::Weekly, &mut named.1, &mut body.weekly),
            _ => {
                problems.push(ReserveProblem::Window(window.to_owned()));
                continue;
            }
        };
        if std::mem::replace(seen, true) {
            problems.push(ReserveProblem::Twice(window));
        }
        match percent.parse() {
            Ok(percent) if (0.0..=100.0).contains(&percent) => *kept = Some(percent),
            Ok(_) | Err(_) => problems.push(ReserveProblem::Percent {
                window,
                given: percent.to_owned(),
            }),
        }
    }
    match problems.is_empty() {
        true => Ok((!given.is_empty()).then_some(body)),
        false => Err(problems),
    }
}

/// An account as the API answers it, and how old its reading was when it did.
#[derive(Serialize)]
struct Listed {
    #[serde(flatten)]
    account: types::QuotaAccount,
    #[serde(skip_serializing_if = "Option::is_none")]
    reading_age_seconds: Option<u64>,
}

impl Listed {
    fn at(now: u64, account: types::QuotaAccount) -> Self {
        let reading = account.reading.as_ref();
        Self {
            reading_age_seconds: reading.map(|r| now.saturating_sub(r.read_at)),
            account,
        }
    }
}

impl fmt::Display for Listed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let types::QuotaAccount {
            account,
            provider,
            credential,
            reserves,
            reading,
            ..
        } = &self.account;
        write!(f, "{account} ({provider}): login {}", credential.state)?;
        if let Some(cause) = &credential.cause {
            write!(f, " ({cause})")?;
        }
        write!(
            f,
            "; reserve {} {}%, {} {}%",
            Window::FiveHour,
            reserves.five_hour,
            Window::Weekly,
            reserves.weekly
        )?;
        let (Some(reading), Some(age)) = (reading, self.reading_age_seconds) else {
            return f.write_str("\n  no usage reading");
        };
        write!(
            f,
            "\n  read {} ago, at {}",
            length(age),
            utc(reading.read_at)
        )?;
        for window in &reading.windows {
            let name = match window.window.as_str() {
                "five_hour" => "five-hour",
                other => other,
            };
            write!(f, "\n  {name} {}% used, ", window.used_percent)?;
            match window.resets_at {
                Some(at) => write!(f, "resets {}", utc(at))?,
                None => f.write_str("no reset given")?,
            }
        }
        Ok(())
    }
}

/// `seconds` in its largest whole unit, and hours with their minutes.
fn length(seconds: u64) -> String {
    match (seconds / 86_400, seconds / 3_600, seconds / 60) {
        (0, 0, 0) => format!("{seconds}s"),
        (0, 0, minutes) => format!("{minutes}m"),
        (0, hours, minutes) => format!("{hours}h{:02}m", minutes % 60),
        (days, ..) => format!("{days}d"),
    }
}

async fn add(ctx: &Ctx, body: &types::QuotaAccountBody) -> Result<(), Error> {
    let admin = with(ctx.epoch()?, "admin")?;
    let account = Listed::at(now(), call!(admin, put_quota_account, body)?);
    ctx.show(&account, || account.to_string())
}

async fn list(ctx: &Ctx) -> Result<(), Error> {
    let read = with(ctx.epoch()?, "read")?;
    let answer = call!(read, list_quota_accounts)?;
    let now = now();
    let accounts: Vec<_> = (answer.accounts.into_iter())
        .map(|account| Listed::at(now, account))
        .collect();
    ctx.show(&serde_json::json!({"accounts": accounts}), || {
        if accounts.is_empty() {
            return "no accounts: register one with cm quota account add".to_owned();
        }
        let lines: Vec<_> = accounts.iter().map(Listed::to_string).collect();
        lines.join("\n")
    })
}

/// Sent once: each reload refreshes the login at the vendor.
async fn reload(ctx: &Ctx, body: &types::QuotaReloadBody) -> Result<(), Error> {
    let token = Token::read(ctx.epoch()?, "admin")?;
    let admin = api::client_within(Some(&token), RELOAD_LIMIT)?;
    let now = call!(admin, reload_quota_credential, body).map_err(|why| match why.retried() {
        true => Error::ReloadUnanswered(Box::new(why)),
        false => why,
    })?;
    ctx.show(&now, || {
        let cause = (now.cause.as_ref()).map_or_else(String::new, |cause| format!(" ({cause})"));
        let read = match &now.prefix {
            Some(prefix) => format!("read a login with sha256 {prefix}"),
            None => "no login was read".to_owned(),
        };
        format!("{}: login {}{cause}; {read}", now.account, now.state)
    })
}

#[cfg(test)]
mod tests {
    use super::length;

    #[test]
    fn a_length_is_told_in_its_largest_unit() {
        for (seconds, wanted) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m"),
            (3_599, "59m"),
            (3_600, "1h00m"),
            (86_399, "23h59m"),
            (86_400, "1d"),
        ] {
            assert_eq!(length(seconds), wanted);
        }
    }
}
