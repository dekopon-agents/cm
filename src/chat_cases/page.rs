//! One invocation per operation. The send and its identity check run together
//! even when the session has changed since the initial check.
use std::fmt;
use std::io::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use serde_json::{Value, json};

use super::config::{Person, Suite};
use crate::spawn::{self, Class, Mode, Spec};

#[derive(Deserialize, PartialEq)]
pub(super) struct Message {
    pub ts: String,
    pub user: Option<String>,
    pub text: String,
    pub blocks: Value,
    pub edited: Option<String>,
    pub files: Vec<File>,
}

#[derive(Deserialize, PartialEq)]
pub(super) struct File {
    pub id: Option<String>,
    pub name: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(super) enum Reply {
    Ready,
    Posted { ts: String },
    Shared { id: String },
    Share { ts: Option<String> },
    Thread { messages: Vec<Message> },
    Workspace,
    User,
    Login,
    ReadAuth { status: Option<u16> },
    Rejected,
    Upload,
    Info,
    Read,
    Unconfirmed,
    Internal,
    Fatal,
    Expired,
}

pub(super) enum Failure {
    Clock(std::time::SystemTimeError),
    Script(std::io::Error),
    Spawn(spawn::Failure),
    Exit(std::process::ExitStatus),
    Decode(serde_json::Error),
    Identity(&'static str),
    ReadAuth(Option<u16>),
    Slack(&'static str),
    Unexpected,
    Expired,
    Unconfirmed(&'static str),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Clock(e) => write!(f, "cannot set a deadline: {e}"),
            Self::Script(e) => write!(f, "preparing run-code: {e}"),
            Self::Spawn(e) => write!(f, "playwright-cli: {e}"),
            Self::Exit(status) => write!(f, "playwright-cli: {status}"),
            // serde errors can quote arbitrary child output.
            Self::Decode(e) => write!(f, "invalid run-code result at {}:{}", e.line(), e.column()),
            Self::Identity(why) | Self::Slack(why) | Self::Unconfirmed(why) => f.write_str(why),
            Self::ReadAuth(status) => {
                f.write_str("Slack auth.test failed while reading")?;
                if let Some(code) = status {
                    write!(f, " (HTTP {code})")?;
                }
                Ok(())
            }
            Self::Unexpected => f.write_str("unexpected run-code result"),
            Self::Expired => f.write_str("case limit reached"),
        }
    }
}

impl Suite {
    pub fn call(
        &self,
        person: &Person,
        mut request: Value,
        remaining: Duration,
    ) -> Result<Reply, Failure> {
        if remaining.is_zero() {
            return Err(Failure::Expired);
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(Failure::Clock)?;
        request["deadline"] = json!((now + remaining).as_millis());
        request["workspace"] = json!(self.workspace.get_ref());
        request["channel"] = json!(self.channel.get_ref());
        request["user"] = json!(person.user.get_ref());

        // A file fits uploads larger than the operating system's argument limit.
        let mut code = tempfile::Builder::new()
            .suffix(".js")
            .tempfile()
            .map_err(Failure::Script)?;
        writeln!(
            code,
            "async page => page.evaluate({}, {request})",
            include_str!("page.js")
        )
        .map_err(Failure::Script)?;
        let output = Spec::new("playwright-cli")
            .current_dir(person.folder.get_ref())
            .arg(format!("-s={}", person.session.get_ref()))
            .args(["--raw", "run-code"])
            .arg(format!("--filename={}", code.path().display()))
            .start(
                "playwright-cli run-code",
                Mode::Run {
                    class: Class::Network,
                    shorter: Some(remaining),
                    stdin: None,
                },
            )
            .map_err(Failure::Spawn)?;
        if !output.status.success() {
            return Err(Failure::Exit(output.status));
        }
        match serde_json::from_slice(&output.stdout).map_err(Failure::Decode)? {
            Reply::Workspace => Err(Failure::Identity("wrong Slack workspace")),
            Reply::User => Err(Failure::Identity("wrong Slack user")),
            Reply::Login => Err(Failure::Identity("Slack auth.test failed")),
            Reply::ReadAuth { status } => Err(Failure::ReadAuth(status)),
            Reply::Rejected => Err(Failure::Slack("Slack rejected the send")),
            Reply::Upload => Err(Failure::Slack("file upload failed before sharing")),
            Reply::Info => Err(Failure::Slack("files.info failed")),
            Reply::Read => Err(Failure::Slack("conversations.replies failed")),
            Reply::Unconfirmed => Err(Failure::Unconfirmed("no confirmation from Slack")),
            Reply::Internal => Err(Failure::Unconfirmed("Slack internal_error")),
            Reply::Fatal => Err(Failure::Unconfirmed("Slack fatal_error")),
            Reply::Expired => Err(Failure::Expired),
            reply => Ok(reply),
        }
    }
}
