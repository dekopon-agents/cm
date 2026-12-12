//! Every way a command fails. A token never appears in one.

use std::fmt;
use std::path::PathBuf;

use crate::api::types::Problem;
use crate::id::Id;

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
    Upgrade {
        min: String,
        sentence: String,
    },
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
    Tool {
        command: String,
        why: String,
    },
    /// A file could not be read or written.
    Io {
        path: String,
        why: std::io::Error,
    },
    /// What the command was given does not hold.
    Input(String),
    MissingEpoch,
    EpochEnvironment(String),
    MissingConfigDirectory,
    Config {
        path: PathBuf,
        why: Box<toml::de::Error>,
    },
    LaneHead {
        lane: Id,
        requested: Id,
        head: String,
    },
    UnknownWorkerLane(Id),
    WorkerSettings {
        lane: Id,
        problems: Vec<String>,
    },
    WorkerStartHeld {
        lane: Id,
        account: String,
    },
    DirectPull {
        repository: String,
        pull: u64,
    },
    DirectSetup(Vec<Error>),
    WorktreeNeedsDirect,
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
            | Self::MissingEpoch
            | Self::EpochEnvironment(_)
            | Self::MissingConfigDirectory
            | Self::Config { .. }
            | Self::LaneHead { .. }
            | Self::UnknownWorkerLane(_)
            | Self::WorkerSettings { .. }
            | Self::WorkerStartHeld { .. }
            | Self::DirectPull { .. }
            | Self::DirectSetup(_)
            | Self::WorktreeNeedsDirect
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
            Self::MissingEpoch => {
                f.write_str("--epoch, CM_EPOCH or an epoch in the user's cm config is needed")
            }
            Self::EpochEnvironment(why) => write!(f, "CM_EPOCH: {why}"),
            Self::MissingConfigDirectory => {
                f.write_str("XDG_CONFIG_HOME or HOME is needed to find the user's cm config")
            }
            Self::Config { path, why } => write!(f, "{}: {}", path.display(), why.message()),
            Self::LaneHead {
                lane,
                requested,
                head,
            } => {
                write!(
                    f,
                    "requested card {requested}, but lane {lane} serves {head} first"
                )
            }
            Self::UnknownWorkerLane(lane) => write!(f, "no row for lane {lane} in the lane table"),
            Self::WorkerSettings { lane, problems } => {
                write!(f, "settings for lane {lane}: {}", problems.join(", "))
            }
            Self::WorkerStartHeld { lane, account } => {
                write!(
                    f,
                    "cannot start lane {lane}: {account} is held by the weekly gauge"
                )
            }
            Self::DirectPull { repository, pull } => {
                write!(
                    f,
                    "{repository} pull request #{pull} requires branch work, but this claim needs direct commits"
                )
            }
            Self::DirectSetup(problems) => f.write_str(
                &problems
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(". "),
            ),
            Self::WorktreeNeedsDirect => f.write_str(
                "this launch has a branch checkout, but this request requires direct commits",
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
