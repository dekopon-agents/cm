//! Every way a command fails. A token never appears in one.

use std::fmt;

use crate::api::types::Problem;

pub(crate) const DIRECT_GRANT: &str = ".cm-direct.toml";

#[derive(Debug)]
pub enum GrantProblem {
    Missing,
    Read(Box<Error>),
    Invalid(Box<toml::de::Error>),
    OtherRepository(String),
}

#[derive(Debug)]
pub enum Error {
    /// The API refused the call; nothing was written.
    Refused(Problem),
    /// The API refused the call's token: a renewed token may be answered otherwise.
    Token(Problem),
    /// The API refused this `cm` as too old.
    Upgrade { min: String, sentence: String },
    /// The API answered 5xx: it may not have seen the call.
    Unavailable(String),
    /// No answer at all: the connection failed or was lost.
    Unreachable(String),
    /// An answer with a key the document does not give: `cm` and the API disagree.
    UnknownKey {
        operation: &'static str,
        key: String,
    },
    /// An answer that does not read as the document says.
    BadReply {
        operation: &'static str,
        why: String,
    },
    /// A Git or `gh` command failed.
    Tool { command: String, why: String },
    /// A file could not be read or written.
    Io { path: String, why: std::io::Error },
    /// What the command was given does not hold.
    Input(String),
    /// An admin token was due for renewal, which is forbidden for that scope.
    RenewAdmin(std::path::PathBuf),
    /// The destination's main does not grant direct commits for the work card.
    DirectGrant {
        repository: String,
        why: GrantProblem,
    },
    /// `.cm/claim.json` was written for another launch.
    Stale(String),
    /// A report never reached the API and was kept in `.cm/unsent.json`.
    Unsent(String),
}

impl Error {
    pub fn io(path: &std::path::Path, why: std::io::Error) -> Self {
        Self::Io {
            path: path.display().to_string(),
            why,
        }
    }

    /// A worker's stderr is captured in its launch log, even with tracing off.
    /// Preserve standalone diagnostics and the prefixes of report outcomes.
    pub(crate) fn diagnostic(&self) -> impl fmt::Display + '_ {
        fmt::from_fn(move |f| {
            if !crate::work::in_worker_log() {
                return fmt::Display::fmt(self, f);
            }
            match self {
                Self::Stale(_) => f.write_str("stale: ")?,
                Self::Unsent(_) => f.write_str("unsent: ")?,
                _ => {}
            }
            fmt::Display::fmt(&self.log_reason(), f)
        })
    }

    /// Diagnostic for tracing. Server sentences, tool output and parse errors can quote
    /// arbitrary text from requests, responses or files.
    pub fn log_reason(&self) -> impl fmt::Display + '_ {
        fmt::from_fn(move |f| match self {
            Self::Refused(p) | Self::Token(p) => match p {
                Problem::Plain(p) => write!(f, "refused {}", p.code),
                Problem::ClaimClosed(p) => write!(f, "refused {}", p.code),
                Problem::UpgradeRequired(p) => write!(f, "refused {}", p.code),
            },
            Self::Upgrade { .. } => f.write_str("refused upgrade_required"),
            Self::Unavailable(_) => f.write_str("the API failed"),
            Self::Unreachable(_) => f.write_str("the API did not answer"),
            Self::UnknownKey { operation, .. } => {
                write!(f, "{operation} answered with an unknown key")
            }
            Self::BadReply { operation, .. } => {
                write!(f, "{operation} answered outside the document")
            }
            Self::Tool { .. } => f.write_str("subprocess failed"),
            Self::Io { why, .. } => write!(f, "{:?}", why.kind()),
            Self::Input(_) => f.write_str("invalid input"),
            Self::RenewAdmin(_) => f.write_str("is an admin token, which is never renewed"),
            Self::DirectGrant { .. } => f.write_str("missing or invalid direct commit grant"),
            Self::Stale(_) => f.write_str("stale claim"),
            Self::Unsent(_) => f.write_str("report was not sent"),
        })
    }

    /// A failure after which the same call is sent again: the API may not have seen it.
    pub fn retried(&self) -> bool {
        match self {
            Self::Unavailable(_) | Self::Unreachable(_) => true,
            Self::Refused(_)
            | Self::Token(_)
            | Self::Upgrade { .. }
            | Self::UnknownKey { .. }
            | Self::BadReply { .. }
            | Self::Tool { .. }
            | Self::Io { .. }
            | Self::Input(_)
            | Self::RenewAdmin(_)
            | Self::DirectGrant { .. }
            | Self::Stale(_)
            | Self::Unsent(_) => false,
        }
    }

    /// A failure the same call sent again may be answered otherwise: no answer, or a refusal
    /// a renewed token or a newer cm may change. `cm work` keeps a report on one, as
    /// `--resend` does.
    pub fn unfinal(&self) -> bool {
        self.retried() || matches!(self, Self::Token(_) | Self::Upgrade { .. })
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(p) | Self::Token(p) => write!(f, "refused {p}"),
            Self::Upgrade { min, sentence } => {
                write!(f, "refused upgrade_required: {sentence}\ncm upgrade {min}")
            }
            Self::Unavailable(why) => write!(f, "the API failed: {why}"),
            Self::Unreachable(why) => write!(f, "the API did not answer: {why}"),
            Self::UnknownKey { operation, key } => write!(
                f,
                "{operation} answered with a key the document does not give: {key}. \
                 cm and the API disagree: upgrade cm, or report the bug"
            ),
            Self::BadReply { operation, why } => {
                write!(f, "{operation} answered outside the document: {why}")
            }
            Self::Tool { command, why } => write!(f, "{command}: {why}"),
            Self::Io { path, why } => write!(f, "{path}: {why}"),
            Self::Input(why) => f.write_str(why),
            Self::RenewAdmin(path) => write!(
                f,
                "{} is an admin token, which is never renewed: mint one for the act, and delete it after",
                path.display()
            ),
            Self::DirectGrant { repository, why } => {
                write!(
                    f,
                    "{repository} does not grant direct commits: origin/main "
                )?;
                match why {
                    GrantProblem::Missing => write!(f, "has no file {DIRECT_GRANT}"),
                    GrantProblem::Read(error) => write!(
                        f,
                        "could not be read for {DIRECT_GRANT}: {}",
                        error.to_string().escape_debug()
                    ),
                    GrantProblem::Invalid(error) => write!(
                        f,
                        "has a {DIRECT_GRANT} that cm cannot parse: {}",
                        error.message().escape_debug()
                    ),
                    GrantProblem::OtherRepository(other) => {
                        write!(f, "has a {DIRECT_GRANT} that names {other:?}")
                    }
                }
            }
            Self::Stale(why) => write!(f, "stale: {why}"),
            Self::Unsent(why) => write!(f, "unsent: {why}"),
        }
    }
}
