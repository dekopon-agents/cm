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
    /// The destination's main does not grant direct commits for the work card.
    DirectGrant {
        repository: String,
        why: GrantProblem,
    },
    /// The destination clone could not be made ready after claiming.
    CloneSetup {
        destination: String,
        origin: String,
        why: Box<Error>,
    },
    /// A claim retried with the lane's main tip names a different mapped origin.
    BaseOriginMismatch {
        repository: String,
        base_origin: String,
        target_origin: String,
    },
    /// `.cm/claim.json` was written for another launch.
    Stale(String),
    /// A report never reached the API and was kept in `.cm/unsent.json`.
    Unsent(String),
    /// A named answer acquired a claim for another card.
    AnswerClaimMismatch { expected: String, claimed: String },
    /// An answer stopped after claiming, and the release did not confirm it was given back.
    AnswerRelease {
        stopped: Box<Error>,
        release: Box<Error>,
        retry: Option<String>,
    },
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
            | Self::DirectGrant { .. }
            | Self::CloneSetup { .. }
            | Self::BaseOriginMismatch { .. }
            | Self::Stale(_)
            | Self::Unsent(_)
            | Self::AnswerClaimMismatch { .. }
            | Self::AnswerRelease { .. } => false,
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
            Self::CloneSetup {
                destination,
                origin,
                why,
            } => write!(f, "could not prepare {destination} from {origin:?}: {why}"),
            Self::BaseOriginMismatch {
                repository,
                base_origin,
                target_origin,
            } => write!(
                f,
                "repository {repository} maps to {target_origin:?}, but the claim's base came from the lane origin {base_origin:?}"
            ),
            Self::Stale(why) => write!(f, "stale: {why}"),
            Self::Unsent(why) => write!(f, "unsent: {why}"),
            Self::AnswerClaimMismatch { expected, claimed } => {
                write!(
                    f,
                    "asked to answer {expected}, but the launch claimed {claimed}"
                )
            }
            Self::AnswerRelease {
                stopped,
                release,
                retry,
            } => {
                write!(f, "{stopped}\ncm: release failed: {release}")?;
                if let Some(command) = retry {
                    write!(f, "\n{command}")?;
                }
                Ok(())
            }
        }
    }
}
