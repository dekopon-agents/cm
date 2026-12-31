//! The subscriptions the API keeps usage for: registering one or changing its place and reserves,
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

pub const EXAMPLE: &str =
    "Example:\n  cm quota set claude:demo --first --until reset --reason rotation";

#[derive(clap::Subcommand)]
pub enum Command {
    /// Register a subscription account or list accounts in the API's order.
    #[command(subcommand)]
    Account(AccountCommand),
    /// Change a login's place or reserves and print the account (admin token).
    ///
    /// Place and reserve changes stand until changed unless you give --until or --past-full.
    /// Use --until reset for the weekly reset or give an RFC 3339 time. This replaces the temporary setting.
    /// --until now ends the temporary setting.
    ///
    /// To keep a login idle, use --reserve five-hour=100 --reserve weekly=100 with no active --past-full.
    /// Each reserve applies only when its window is reported.
    /// Check both reserves are in force with cm quota account list.
    /// A temporary setting can override standing reserves.
    ///
    /// --past-full can spend money beyond the subscription. It requires the owner's word for that login.
    /// Any place or reserves given with --past-full expire with it, by default at the weekly reset.
    /// --past-full never lifts the five-hour limit.
    #[command(verbatim_doc_comment, after_help = EXAMPLE)]
    Set(Set),
    /// The logins the API reads usage with.
    #[command(subcommand)]
    Credential(CredentialCommand),
}

#[derive(clap::Args)]
pub struct Set {
    /// A registered account: codex or claude:<profile>.
    account: String,
    /// Try this login first for its provider.
    #[arg(long)]
    first: bool,
    /// Try this login last for its provider.
    #[arg(long)]
    last: bool,
    /// Keep back 0 to 100 percent of five-hour or weekly. Each at most once.
    #[arg(long = "reserve", value_name = "WINDOW=PERCENT")]
    reserves: Vec<String>,
    /// Allow paid use past the weekly limit with the owner's permission.
    /// See paid usage in cm quota account list.
    #[arg(long)]
    past_full: bool,
    /// End the temporary setting at reset, now or an RFC 3339 time.
    #[arg(long, value_name = "END")]
    until: Option<String>,
    /// Why, for the account's record.
    #[arg(long)]
    reason: String,
}

#[derive(clap::Subcommand)]
pub enum AccountCommand {
    /// Register a subscription account (admin token). Use `cm quota set` for changes.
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
    /// List accounts in API order with effective reserves, temporary settings, signed-out
    /// machines and the latest usage reading (read token). Asks no vendor for a new one.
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
                reserves: read_reserves(&reserves).map_err(Error::Quota)?,
                reason,
            };
            let admin = with(ctx.epoch()?, "admin")?;
            show(ctx, call!(admin, put_quota_account, &body)?)
        }
        Command::Account(AccountCommand::List) => list(ctx).await,
        Command::Set(change) => {
            let body = change.body()?;
            let admin = with(ctx.epoch()?, "admin")?;
            show(ctx, call!(admin, set_quota, &body)?)
        }
        Command::Credential(CredentialCommand::Reload { account, reason }) => {
            reload(ctx, &types::QuotaReloadBody { account, reason }).await
        }
    }
}

impl Set {
    fn body(self) -> Result<types::QuotaSetBody, Error> {
        let mut problems = Vec::new();
        let place = match (self.first, self.last) {
            (true, false) => Some(types::QuotaPlace::First),
            (false, true) => Some(types::QuotaPlace::Last),
            (false, false) => None,
            (true, true) => {
                problems.push(Problem::BothPlaces);
                None
            }
        };
        let changes = self.first || self.last || self.past_full || !self.reserves.is_empty();
        match (changes, self.until.as_deref()) {
            (true, Some("now")) => problems.push(Problem::ChangeAndClear),
            (false, Some("now")) | (true, _) => {}
            (false, _) => problems.push(Problem::NoChange),
        }
        let reserves = read_reserves(&self.reserves).unwrap_or_else(|errors| {
            problems.extend(errors);
            None
        });
        if !problems.is_empty() {
            return Err(Error::Quota(problems));
        }
        Ok(types::QuotaSetBody {
            account: self.account,
            place,
            reserves,
            past_full: self.past_full.then_some(true),
            until: self.until,
            reason: self.reason,
        })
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

/// Problems reported together before sending a quota change.
#[derive(Debug)]
pub enum Problem {
    BothPlaces,
    NoChange,
    ChangeAndClear,
    /// It has no `=`.
    Shape(String),
    Window(String),
    Percent {
        window: Window,
        given: String,
    },
    Twice(Window),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BothPlaces => f.write_str("choose only one of --first and --last"),
            Self::NoChange => f.write_str(
                "nothing to change: give --first, --last, --reserve, --past-full or --until now",
            ),
            Self::ChangeAndClear => {
                f.write_str("use --until now alone to end the temporary setting")
            }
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
fn read_reserves(given: &[String]) -> Result<Option<types::ReserveBody>, Vec<Problem>> {
    let mut body = types::ReserveBody::default();
    let mut named = (false, false);
    let mut problems = Vec::new();
    for text in given {
        let Some((window, percent)) = text.split_once('=') else {
            problems.push(Problem::Shape(text.clone()));
            continue;
        };
        let (window, seen, kept) = match window {
            "five-hour" => (Window::FiveHour, &mut named.0, &mut body.five_hour),
            "weekly" => (Window::Weekly, &mut named.1, &mut body.weekly),
            _ => {
                problems.push(Problem::Window(window.to_owned()));
                continue;
            }
        };
        if std::mem::replace(seen, true) {
            problems.push(Problem::Twice(window));
        }
        match percent.parse() {
            Ok(percent) if (0.0..=100.0).contains(&percent) => *kept = Some(percent),
            Ok(_) | Err(_) => problems.push(Problem::Percent {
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
            place,
            reserves,
            temporary,
            logins,
            reading,
            ..
        } = &self.account;
        write!(f, "{account} ({provider}): login {}", credential.state)?;
        if let Some(cause) = &credential.cause {
            write!(f, " ({cause})")?;
        }
        write!(
            f,
            "; place {place}; reserve {} {}%, {} {}%",
            Window::FiveHour,
            reserves.five_hour,
            Window::Weekly,
            reserves.weekly
        )?;
        if let Some(setting) = temporary {
            write!(f, "\n  temporary until {}", setting.until)?;
            if let Some(place) = setting.place {
                write!(f, "; {place}")?;
            }
            if let Some(percent) = setting.reserves.five_hour {
                write!(f, "; reserve five-hour {percent}%")?;
            }
            if let Some(percent) = setting.reserves.weekly {
                write!(f, "; reserve weekly {percent}%")?;
            }
            let past_full = if setting.past_full { "on" } else { "off" };
            write!(f, "; past-full {past_full}; {}", setting.reason)?;
        } else {
            f.write_str("\n  no temporary setting")?;
        }
        for login in logins {
            if login.state == types::LoginWord::SignedOut {
                write!(f, "\n  signed out on {}", login.machine)?;
            }
        }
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
        if let Some(credit) = &reading.credit {
            write!(f, "\n  credit {credit}")?;
            let unread = credit.freshness == types::FreshnessWord::Unread;
            if unread {
                f.write_str(", unread")?;
            }
            if unread
                || credit.read_at != reading.read_at
                || credit.age_minutes != reading.age_minutes
            {
                write!(
                    f,
                    ", last read {} ago, at {}",
                    length(credit.age_minutes.saturating_mul(60)),
                    utc(credit.read_at)
                )?;
            }
        }
        Ok(())
    }
}

impl fmt::Display for types::QuotaCredit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.enabled {
            return f.write_str("off");
        }
        let amount = |value: f64| match self.usd_cents {
            Some(true) => dollars(value),
            Some(false) | None => value.to_string(),
        };
        match (
            self.used_credits.map(amount),
            self.monthly_limit.map(amount),
        ) {
            (Some(used), Some(limit)) => write!(f, "{used} of {limit} used"),
            (Some(used), None) => write!(f, "{used} used, no monthly limit"),
            (None, Some(limit)) => write!(f, "usage unknown, monthly limit {limit}"),
            (None, None) => f.write_str("usage unknown, no monthly limit"),
        }
    }
}

fn dollars(cents: f64) -> String {
    let mut amount = format!("{:.2}", cents.abs() / 100.0);
    if let Some(mut point) = amount.find('.') {
        while point > 3 {
            point -= 3;
            amount.insert(point, ',');
        }
    }
    let sign = if cents < 0.0 { "-" } else { "" };
    format!("{sign}${amount}")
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

fn show(ctx: &Ctx, account: types::QuotaAccount) -> Result<(), Error> {
    let account = Listed::at(now(), account);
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
