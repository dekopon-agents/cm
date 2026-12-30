//! Play a suite in order. A lost send result is final: never try to find
//! the root by searching the channel or by sending the question again.
mod config;
mod page;

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use config::{Case, Check, Person, Suite, When};
use page::{Failure, Message, Reply};
use serde_json::{Value, json};

use crate::{Ctx, Error};

const POLL: Duration = Duration::from_secs(2);
const QUIET: Duration = Duration::from_secs(10);

pub(super) const HELP: &str = r#"cm chat-cases cases.toml

Sends real messages and files. Run one suite at a time in the channel.
Open the Slack web client in each named playwright-cli session and sign in
first. Replace the example IDs. Paths are relative to the TOML file.

Each case starts a new thread. The limit includes sending, polling every two
seconds and ten seconds without a change. A step runs now (the default),
when the bot has begun replying to the previous step, or when it has answered
(a reply followed by ten quiet seconds). Checks cover all bot messages in the
thread. To require a reply to the last step, look for text unique to that reply
or set min accordingly. Matching is case sensitive. min defaults to 1.
mention and no_deletions default to false.

Exit 0 for all passed, 1 for any failed, 2 for setup or identity errors.
Check the channel before rerunning a case with an unconfirmed send.

Example cases.toml

workspace = "T00000000"
channel = "C00000000"
bot = "U00000000"

[who.first]
session = "first"
folder = "."
user = "U00000001"

[who.second]
session = "second"
folder = "."
user = "U00000002"

[[cases]]
name = "export"
limit_seconds = 120
say = [
  { who = "first", text = "List three colors", mention = true, when = "now" },
  { who = "second", text = "Export those as CSV", when = "answered" },
  # Optional step with a file
  # { who = "first", text = "Include these", file = "more.txt", when = "begun" },
]
[cases.check]
contains = ["blue"]
excludes = ["error"]
min = 1
max = 3
file_suffix = ".csv"
no_deletions = true"#;

pub(super) fn run(ctx: &Ctx, path: &Path) -> Result<ExitCode, Error> {
    let suite = Suite::read(path)?;
    // Refuse a missing or misidentified session before *any* speaker posts.
    let mut checked = HashSet::new();
    for case in suite.cases.get_ref() {
        for step in case.say.get_ref() {
            let who = step.who.get_ref();
            if checked.insert(who) {
                let person = &suite.who[who];
                let failure =
                    match suite.call(person, json!({"action":"check"}), Duration::from_secs(30)) {
                        Ok(Reply::Ready) => continue,
                        Ok(_) => Failure::Unexpected,
                        Err(e) => e,
                    };
                return Err(Error::Input(format!(
                    "{who}: {failure}. Check the folder and open the signed-in Slack session."
                )));
            }
        }
    }

    let mut code = ExitCode::SUCCESS;
    for case in suite.cases.get_ref() {
        let name = case.name.get_ref();
        let mut play = Play {
            suite: &suite,
            case,
            start: Instant::now(),
            #[cfg(debug_assertions)]
            start_after_poll: std::env::var_os("CM_TEST_CHAT_START_AFTER_POLL").is_some(),
            root: None,
            seen: HashSet::new(),
        };
        match play.run() {
            Ok(()) => ctx.show(&json!({"case":name, "status":"pass"}), || {
                format!("pass {name}")
            })?,
            Err(problem) => {
                let link = play.root.map(|ts| {
                    format!(
                        "https://app.slack.com/client/{}/{}/thread/{}-{ts}",
                        suite.workspace.get_ref(),
                        suite.channel.get_ref(),
                        suite.channel.get_ref()
                    )
                });
                let reason = match &problem {
                    Problem::Unconfirmed(e) if link.is_none() => {
                        format!("first send unconfirmed, thread link unavailable ({e})")
                    }
                    _ => problem.to_string(),
                };
                ctx.show(
                    &json!({"case":name, "status":"fail", "reason":reason, "link":link}),
                    || {
                        format!(
                            "fail {name}: {reason}{}",
                            link.map(|s| format!(" {s}")).unwrap_or_default()
                        )
                    },
                )?;
                if matches!(problem, Problem::Setup(_)) {
                    return Ok(ExitCode::from(2));
                }
                code = ExitCode::FAILURE;
            }
        }
    }
    Ok(code)
}

enum Problem {
    Setup(Failure),
    Call(Failure),
    Unconfirmed(Failure),
    NoLink(Failure),
    Waiting(When),
    TooFew(usize, usize),
    TooMany(usize, usize),
    Missing(String),
    Forbidden(String),
    File(String),
    Deleted,
    Changing,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Setup(e) => write!(f, "{e}. Check the signed-in Slack session."),
            Self::Call(e) => write!(f, "{e}"),
            Self::Unconfirmed(e) => write!(f, "send unconfirmed ({e})"),
            Self::NoLink(Failure::Expired) => {
                f.write_str("file share timestamp missing, thread link unavailable")
            }
            Self::NoLink(e) => write!(f, "thread link unavailable ({e})"),
            Self::Waiting(When::Begun) => f.write_str("bot did not begin an answer"),
            Self::Waiting(When::Answered) => f.write_str("bot did not finish an answer"),
            Self::Waiting(When::Now) | Self::Changing => {
                f.write_str("thread did not stay unchanged for ten seconds")
            }
            Self::TooFew(n, min) => write!(f, "{n} bot messages, expected at least {min}"),
            Self::TooMany(n, max) => write!(f, "{n} bot messages, expected at most {max}"),
            Self::Missing(s) => write!(f, "missing text {s:?}"),
            Self::Forbidden(s) => write!(f, "forbidden text {s:?}"),
            Self::File(s) => write!(f, "missing file ending in {s:?}"),
            Self::Deleted => f.write_str("a bot message disappeared"),
        }
    }
}

impl From<Failure> for Problem {
    fn from(e: Failure) -> Self {
        match e {
            Failure::Identity(_)
            | Failure::Script(_)
            | Failure::Spawn(crate::spawn::Failure::CouldNotStart { .. }) => Self::Setup(e),
            _ => Self::Call(e),
        }
    }
}

enum Sent {
    Post(String),
    File(String),
}

struct Play<'a> {
    suite: &'a Suite,
    case: &'a Case,
    start: Instant,
    #[cfg(debug_assertions)]
    start_after_poll: bool,
    root: Option<String>,
    seen: HashSet<String>,
}

impl Play<'_> {
    fn left(&self) -> Duration {
        let limit = Duration::from_secs((*self.case.limit_seconds.get_ref()).into());
        #[cfg(debug_assertions)]
        if self.start_after_poll {
            return limit;
        }
        limit.saturating_sub(self.start.elapsed())
    }

    fn poll_again(&mut self, since: Instant) -> bool {
        // Let the browser fixture complete one poll before starting the case clock.
        // Each earlier call still has the case limit as its own bound.
        #[cfg(debug_assertions)]
        if std::mem::take(&mut self.start_after_poll) {
            self.start = Instant::now();
            return true;
        }
        std::thread::sleep(POLL.saturating_sub(since.elapsed()).min(self.left()));
        !self.left().is_zero()
    }

    fn run(&mut self) -> Result<(), Problem> {
        let steps = self.case.say.get_ref();
        for (i, step) in steps.iter().enumerate() {
            let person = &self.suite.who[step.who.get_ref()];
            let mut text = step.text.get_ref().clone();
            if step.mention {
                text = format!("<@{}> {text}", self.suite.bot.get_ref());
            }
            let request =
                json!({"action":"send", "text":text, "ts":self.root, "upload":step.upload});
            let mut sent = match self.suite.call(person, request, self.left()) {
                Ok(Reply::Posted { ts }) if timestamp(&ts).is_some() => Sent::Post(ts),
                Ok(Reply::Shared { id }) => Sent::File(id),
                Ok(_) => return Err(Problem::Unconfirmed(Failure::Unexpected)),
                Err(
                    e @ (Failure::Unconfirmed(_)
                    | Failure::Decode(_)
                    | Failure::Exit(_)
                    | Failure::Spawn(
                        crate::spawn::Failure::Broke { .. }
                        | crate::spawn::Failure::TimedOut { .. },
                    )),
                ) => return Err(Problem::Unconfirmed(e)),
                Err(e) => return Err(e.into()),
            };
            if self.root.is_none() {
                let ts = match sent {
                    Sent::Post(ts) => ts,
                    Sent::File(id) => self.share(person, &id)?,
                };
                self.root = Some(ts.clone());
                sent = Sent::Post(ts);
            }
            let next = steps
                .get(i + 1)
                .map(|s| s.when.as_ref().map_or(When::Now, |w| *w.get_ref()));
            if next != Some(When::Now) {
                self.wait(person, &sent, next)?;
            }
        }
        Ok(())
    }

    fn share(&mut self, person: &Person, id: &str) -> Result<String, Problem> {
        loop {
            let since = Instant::now();
            let request = json!({"action":"share", "id":id});
            match self.suite.call(person, request, self.left()) {
                Ok(Reply::Share { ts: Some(ts) }) if timestamp(&ts).is_some() => return Ok(ts),
                Ok(Reply::Share { .. }) => (),
                Ok(_) => return Err(Problem::NoLink(Failure::Unexpected)),
                Err(e @ Failure::Identity(_)) => return Err(Problem::Setup(e)),
                Err(e) => return Err(Problem::NoLink(e)),
            }
            if !self.poll_again(since) {
                return Err(Problem::NoLink(Failure::Expired));
            }
        }
    }

    fn wait(&mut self, person: &Person, sent: &Sent, next: Option<When>) -> Result<(), Problem> {
        let mut last = None;
        let mut changed = Instant::now();
        loop {
            let since = Instant::now();
            let request = json!({"action":"replies", "ts":self.root});
            let messages = match self.suite.call(person, request, self.left()) {
                Ok(Reply::Thread { messages }) => messages,
                Ok(_) => return Err(Failure::Unexpected.into()),
                Err(e) => {
                    // The case limit can fall inside the last read just as
                    // easily as in the sleep. Report the last complete poll.
                    let expired = matches!(e, Failure::Expired)
                        || (matches!(e, Failure::Spawn(crate::spawn::Failure::TimedOut { .. }))
                            && self.left().is_zero());
                    if expired && let Some((_, problem)) = last {
                        return Err(problem);
                    }
                    return Err(e.into());
                }
            };
            if last.as_ref().map(|(snapshot, _)| snapshot) != Some(&messages) {
                changed = Instant::now();
            }
            let quiet = changed.elapsed() >= QUIET;
            let bot: Vec<_> = messages
                .iter()
                .filter(|m| m.user.as_ref() == Some(self.suite.bot.get_ref()))
                .collect();
            if self.case.check.no_deletions {
                let current = bot.iter().map(|m| m.ts.clone()).collect();
                if !self.seen.is_subset(&current) {
                    return Err(Problem::Deleted);
                }
                self.seen = current;
            }
            let problem = if let Some(when) = next {
                // A file reply has no post timestamp. Match the uploaded ID
                // in the thread, never the text of its comment.
                let after = match sent {
                    Sent::Post(ts) => timestamp(ts),
                    Sent::File(id) => messages
                        .iter()
                        .find(|m| m.files.iter().any(|f| f.id.as_ref() == Some(id)))
                        .and_then(|m| timestamp(&m.ts)),
                };
                if after.is_some_and(|ts| bot.iter().any(|m| timestamp(&m.ts) > Some(ts)))
                    && (when == When::Begun || quiet)
                {
                    return Ok(());
                }
                Problem::Waiting(when)
            } else {
                match self.case.check.judge(&bot) {
                    Ok(()) if quiet => return Ok(()),
                    Ok(()) => Problem::Changing,
                    Err(problem) => problem,
                }
            };
            if !self.poll_again(since) {
                return Err(problem);
            }
            last = Some((messages, problem));
        }
    }
}

fn timestamp(ts: &str) -> Option<(u64, u32)> {
    let (secs, micros) = ts.split_once('.')?;
    Some((secs.parse().ok()?, micros.parse().ok()?))
}

impl Check {
    fn judge(&self, bot: &[&Message]) -> Result<(), Problem> {
        if bot.len() < self.minimum() {
            return Err(Problem::TooFew(bot.len(), self.minimum()));
        }
        if let Some(max) = &self.max
            && bot.len() > *max.get_ref()
        {
            return Err(Problem::TooMany(bot.len(), *max.get_ref()));
        }
        let mut text = String::new();
        for message in bot {
            text.push_str(&message.text);
            text.push('\n');
            block_text(&message.blocks, &mut text);
            text.push('\n');
        }
        for word in &self.contains {
            if !text.contains(word.get_ref()) {
                return Err(Problem::Missing(word.get_ref().clone()));
            }
        }
        for word in &self.excludes {
            if text.contains(word.get_ref()) {
                return Err(Problem::Forbidden(word.get_ref().clone()));
            }
        }
        if let Some(suffix) = &self.file_suffix
            && !bot.iter().flat_map(|m| &m.files).any(|file| {
                file.name
                    .as_ref()
                    .is_some_and(|name| name.ends_with(suffix.get_ref()))
            })
        {
            return Err(Problem::File(suffix.get_ref().clone()));
        }
        Ok(())
    }
}

// Slack nests rich text in sections, fields and table rows. Include display
// strings, not structural fields such as type, block_id or action_id.
fn block_text(value: &Value, out: &mut String) {
    match value {
        Value::Array(values) => {
            for v in values {
                block_text(v, out);
            }
        }
        Value::Object(fields) => {
            let kind = fields.get("type").and_then(Value::as_str);
            if kind == Some("link")
                && !fields.contains_key("text")
                && let Some(url) = fields.get("url").and_then(Value::as_str)
            {
                out.push_str(url);
            }
            for (key, v) in fields {
                if let Value::String(s) = v {
                    if matches!(key.as_str(), "text" | "alt_text" | "fallback") {
                        out.push_str(s);
                    }
                } else {
                    block_text(v, out);
                }
            }
            if matches!(
                kind,
                Some(
                    "raw_text"
                        | "raw_number"
                        | "plain_text"
                        | "mrkdwn"
                        | "markdown"
                        | "rich_text_section"
                )
            ) {
                out.push('\n');
            }
        }
        _ => (),
    }
}
