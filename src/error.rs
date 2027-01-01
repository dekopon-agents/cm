//! Every way a command fails. A token never appears in one.

use std::fmt;
use std::path::PathBuf;

use crate::api::types::{EngineRow, Problem, StateWord};
use crate::api::{AddressProblem, AddressSource};
use crate::id::Id;

pub(crate) const DIRECT_GRANT: &str = ".cm-direct.toml";

#[derive(Debug)]
pub enum GrantProblem {
    Missing,
    Read(Box<Error>),
    Invalid(Box<toml::de::Error>),
    OtherRepository(String),
}

/// Why `card first` will not move a card.
#[derive(Debug)]
pub enum Unmovable {
    /// A preflight, gate or bug card: cm made it and seats it.
    MadeByCm(&'static str),
    /// Claimed or submitted.
    Started(StateWord),
    /// Shipped or cancelled.
    Finished(StateWord),
}

/// The engine a claim is to be started on and the one its worker was.
#[derive(Debug)]
pub struct EngineMismatch {
    /// None for the lane's first, which the API leaves unsaid.
    pub claimed: Option<EngineRow>,
    pub started: EngineRow,
}

#[derive(Debug)]
pub enum Error {
    /// The API refused the call; nothing was written.
    Refused(Problem),
    Landing(crate::run::landing::Stop),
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
    /// The API's address would not keep a token private: nothing was sent.
    Address {
        source: AddressSource,
        why: AddressProblem,
    },
    /// A write that changes a card was given no usable reason: nothing was sent.
    Reason(crate::reason::Problem),
    Review(crate::review::Failure),
    /// `cm capture` was given a file it does not import: nothing was recorded.
    Transcript {
        path: PathBuf,
        why: crate::harness::transcript::Refusal,
    },
    /// `connector add` found a file where it would write the secret: nothing was sent.
    SecretExists(PathBuf),
    /// The API made the connector and handed its secret back, and the secret is not at
    /// `path`: in the file `aside` names, or nowhere.
    SecretNotKept {
        connector: String,
        path: PathBuf,
        aside: Option<PathBuf>,
        why: std::io::Error,
    },
    /// The API revoked the connector, and its secret file is still there.
    SecretNotDeleted {
        connector: String,
        path: PathBuf,
        why: std::io::Error,
    },
    /// Invalid quota options, reported together before sending the request.
    Quota(Vec<crate::quota::Problem>),
    /// `quota credential reload` got no answer, or a 5xx: the reload may go on in the API.
    ReloadUnanswered(Box<Error>),
    /// Registration stopped after the API confirmed the preceding files.
    Registration {
        path: String,
        registered: Vec<String>,
        why: Box<Error>,
    },
    /// A child's file is on origin's main at `commit`, and its registration there failed.
    ChildUnregistered {
        path: String,
        commit: String,
        why: Box<Error>,
    },
    /// `card first` was given a card that is not a waiting work card.
    Unmovable {
        card: String,
        why: Unmovable,
    },
    /// The card, board and queue could not be reconciled after a fresh read.
    LaneChanged {
        lane: String,
        card: String,
    },
    MissingEpoch,
    EpochEnvironment(String),
    MissingConfigDirectory,
    Config {
        path: PathBuf,
        why: Box<toml::de::Error>,
    },
    UnknownWorkerLane(Id),
    WorkerCommandNeedsLaunch,
    MergeNeedsLoop,
    WorkerWithoutKit(Id),
    AttemptConflict(Id),
    /// A total over this epoch's runs would be short.
    RunsUnread {
        epoch: Id,
        why: Box<Error>,
    },
    SpendResetNeedsTerminal,
    SpendResetCancelled,
    SpendResetPastEnd {
        path: PathBuf,
        offset: u64,
        length: u64,
    },
    WorkerSettings {
        lane: Id,
        problems: Vec<String>,
    },
    MissingQuotaLogin(String),
    WorkerStartHeld {
        lane: Id,
        reason: String,
    },
    /// The claimed card is to be started on another engine than the worker was.
    OtherEngine {
        card: String,
        engines: Box<EngineMismatch>,
        /// The caller did not name this card, so it chose the engine without reading it.
        unnamed: bool,
    },
    UsageHeld {
        account: String,
        reason: String,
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
    /// A repository could not be cloned, or its clone made ready.
    CloneSetup {
        repository: String,
        origin: String,
        why: Box<Error>,
    },
    StudyTable {
        name: String,
        why: Box<Error>,
    },
    /// The lane table is in no checkout that cm can read card files from.
    LanesOutsideCheckout {
        lanes: PathBuf,
        why: Box<Error>,
    },
    /// The registered card file, which names the repository a claim's base comes from, can't be
    /// read from the lane table's checkout.
    CardFile {
        reference: String,
        checkout: PathBuf,
        why: Box<Error>,
    },
    /// The API needs a base for a claim, but the lane's queue shows no card it could take, so no
    /// file names the repository.
    NoCardForBase {
        lane: Id,
        under: Option<Id>,
    },
    /// A claim sent with a base names a target of a different origin.
    BaseOriginMismatch {
        repository: String,
        base_origin: String,
        target_origin: String,
    },
    /// Origin refused the commit a claim checks out by id as an object it does not hold,
    /// and the same claim set up again fetches from the same origin.
    NotInOrigin {
        commit: String,
        origin: String,
        why: Box<Error>,
    },
    /// `cm work --until-dry` had two claims in a row given back.
    GivenBackTwice {
        lane: Id,
        claims: Box<[crate::work::dry::GivenBack; 2]>,
    },
    /// `.cm/claim.json` was written for another launch.
    Stale(String),
    /// A report never reached the API and was kept in `.cm/unsent.json`.
    Unsent(String),
    /// The live API can send an answer this cm cannot read: every reason, sorted.
    Incompatible(Vec<String>),
    /// `auth login` stopped before the login was kept anywhere.
    Auth(Box<crate::auth::Failure>),
    /// A named answer acquired a claim for another card.
    AnswerClaimMismatch {
        expected: String,
        claimed: String,
    },
    /// What a command says of a card's line is refused: nothing was sent.
    Line(crate::line::Refused),
    /// A line's versions were printed, but not the count of its failed builds.
    LineUncounted(Box<Error>),
    /// Two builds failed on the line. The successor was not registered.
    LineStopped(Box<crate::line::Stopped>),
    /// The new version's arguments are all required, and only for replace.
    ReplacementArgs,
    /// `card cancel` or `card bug` would end work in progress: nothing was sent.
    InProgress(crate::plan::InProgress),
    /// `card create --replaces` replaced nothing, or can't tell.
    NotReplaced(Box<crate::plan::NotReplaced>),
    /// `clobber scan` could not record these epochs' pairs, each with why.
    Unscanned(Vec<(Id, Error)>),
    /// `card repin --behind` went on past these cards, whose re-pins the API refused.
    NotRepinned(Vec<String>),
    /// A why that did not pass cm's checks, every problem named; nothing was sent.
    Why(Vec<crate::adjudicate::why::Problem>),
    /// Problems in a writer's local promise declaration.
    Promises(Vec<crate::promises::Problem>),
    /// A card a built packet reads that the API did not serve: the packet is not built.
    PacketCard {
        card: String,
        why: Box<Error>,
    },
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
            | Self::Landing(_)
            | Self::Token(_)
            | Self::Upgrade { .. }
            | Self::UnknownKey { .. }
            | Self::BadReply { .. }
            | Self::Tool { .. }
            | Self::Io { .. }
            | Self::Reason(_)
            | Self::Review(_)
            | Self::Transcript { .. }
            | Self::Input(_)
            | Self::Address { .. }
            | Self::SecretExists(_)
            | Self::SecretNotKept { .. }
            | Self::SecretNotDeleted { .. }
            | Self::Quota(_)
            | Self::ReloadUnanswered(_)
            | Self::Registration { .. }
            | Self::ChildUnregistered { .. }
            | Self::Unmovable { .. }
            | Self::LaneChanged { .. }
            | Self::MissingEpoch
            | Self::EpochEnvironment(_)
            | Self::MissingConfigDirectory
            | Self::Config { .. }
            | Self::UnknownWorkerLane(_)
            | Self::WorkerCommandNeedsLaunch
            | Self::MergeNeedsLoop
            | Self::WorkerWithoutKit(_)
            | Self::AttemptConflict(_)
            | Self::RunsUnread { .. }
            | Self::SpendResetNeedsTerminal
            | Self::SpendResetCancelled
            | Self::SpendResetPastEnd { .. }
            | Self::WorkerSettings { .. }
            | Self::MissingQuotaLogin(_)
            | Self::WorkerStartHeld { .. }
            | Self::OtherEngine { .. }
            | Self::UsageHeld { .. }
            | Self::DirectPull { .. }
            | Self::DirectSetup(_)
            | Self::WorktreeNeedsDirect
            | Self::DirectGrant { .. }
            | Self::CloneSetup { .. }
            | Self::StudyTable { .. }
            | Self::LanesOutsideCheckout { .. }
            | Self::CardFile { .. }
            | Self::NoCardForBase { .. }
            | Self::BaseOriginMismatch { .. }
            | Self::NotInOrigin { .. }
            | Self::GivenBackTwice { .. }
            | Self::Stale(_)
            | Self::Unsent(_)
            | Self::AnswerClaimMismatch { .. }
            | Self::Incompatible(_)
            | Self::Auth(_)
            | Self::Line(_)
            | Self::LineUncounted(_)
            | Self::LineStopped(_)
            | Self::ReplacementArgs
            | Self::InProgress(_)
            | Self::NotReplaced(_)
            | Self::Unscanned(_)
            | Self::NotRepinned(_)
            | Self::Why(_)
            | Self::Promises(_)
            | Self::PacketCard { .. }
            | Self::AnswerRelease { .. } => false,
        }
    }

    /// A failure the same call sent again may be answered otherwise: no answer, or a refusal
    /// a renewed token or a newer cm may change. `cm work` keeps a report on one, as
    /// `--resend` does.
    pub fn unfinal(&self) -> bool {
        self.retried()
            || matches!(
                self,
                Self::Token(_)
                    | Self::Upgrade { .. }
                    | Self::Io { .. }
                    | Self::Input(_)
                    | Self::Address { .. }
            )
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reason(problem) => problem.fmt(f),
            Self::Review(why) => write!(f, "review: {why}"),
            Self::Transcript { path, why } => write!(f, "{}: {why}", path.display()),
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
            Self::Input(why) | Self::MissingQuotaLogin(why) => f.write_str(why),
            Self::Landing(stop) => stop.fmt(f),
            Self::Address { source, why } => {
                let source = match source {
                    AddressSource::Environment => "CM_API",
                    AddressSource::Config => "api in the user's cm config",
                };
                write!(f, "the API's address, from {source}, ")?;
                match why {
                    AddressProblem::NoScheme => f.write_str("has no scheme")?,
                    AddressProblem::Unreadable { scheme, why } => {
                        write!(f, "has the scheme {scheme:?} and cannot be read ({why})")?;
                    }
                    AddressProblem::Scheme(scheme) => write!(f, "has the scheme {scheme:?}")?,
                }
                f.write_str(
                    ": nothing was sent. Use https://<host>; http:// is only for a loopback IP address, such as http://127.0.0.1:<port>",
                )
            }
            Self::SecretExists(path) => write!(
                f,
                "{} already exists, and a connector's secret is never written over: nothing was sent. Revoke that connector, or move the file, first",
                path.display()
            ),
            Self::SecretNotKept {
                connector,
                path,
                aside: Some(aside),
                why,
            } => write!(
                f,
                "connector {connector} was made and its secret is in {}, which could not be linked to {}: {why}. Move it there by hand",
                aside.display(),
                path.display()
            ),
            Self::SecretNotKept {
                connector,
                path,
                aside: None,
                why,
            } => write!(
                f,
                "connector {connector} was made, and its secret could not be written beside {}: {why}. No copy is kept: revoke it with `cm connector revoke {connector} --reason <why>` and add one under another name",
                path.display()
            ),
            Self::SecretNotDeleted {
                connector,
                path,
                why,
            } => write!(
                f,
                "connector {connector} is revoked, and its secret file {} was not deleted: {why}",
                path.display()
            ),
            Self::RunsUnread { epoch, why } => {
                write!(f, "epoch {epoch}'s runs can't be read: {why}")
            }
            Self::Unmovable { card, why } => match why {
                Unmovable::MadeByCm(kind) => write!(
                    f,
                    "{card} is a {kind} card, made by cm: only a waiting work card goes first"
                ),
                Unmovable::Started(state) => write!(
                    f,
                    "{card} has started ({state}): only a waiting work card goes first"
                ),
                Unmovable::Finished(state) => write!(
                    f,
                    "{card} has finished ({state}): only a waiting work card goes first"
                ),
            },
            Self::LaneChanged { lane, card } => write!(
                f,
                "reads of {lane} still disagree about {card}. Check cm queue --lane {lane} and try again"
            ),
            Self::MissingEpoch => {
                f.write_str("--epoch, CM_EPOCH or an epoch in the user's cm config is needed")
            }
            Self::EpochEnvironment(why) => write!(f, "CM_EPOCH: {why}"),
            Self::MissingConfigDirectory => {
                f.write_str("XDG_CONFIG_HOME or HOME is needed to find the user's cm config")
            }
            Self::Config { path, why } => write!(f, "{}: {}", path.display(), why.message()),
            Self::UnknownWorkerLane(lane) => write!(f, "no row for lane {lane} in the lane table"),
            Self::WorkerCommandNeedsLaunch => {
                f.write_str("a given command needs --launch <id> for a recorded launch")
            }
            Self::MergeNeedsLoop => {
                f.write_str("only `cm run --loop` starts merge work and submits its result")
            }
            Self::WorkerWithoutKit(lane) => write!(
                f,
                "lane {lane} has no kit. Use a recorded launch with --launch <id> -- <command>"
            ),
            Self::AttemptConflict(id) => write!(
                f,
                "conflicting ending for attempt {id}, original receipt kept"
            ),
            Self::SpendResetNeedsTerminal => {
                f.write_str("cm spend reset requires confirmation on a terminal")
            }
            Self::SpendResetCancelled => f.write_str("spend reset cancelled"),
            Self::SpendResetPastEnd {
                path,
                offset,
                length,
            } => write!(
                f,
                "{}: spend reset at byte {offset} is past the end of the {length}-byte history",
                path.display()
            ),
            Self::WorkerSettings { lane, problems } => {
                write!(f, "settings for lane {lane}: {}", problems.join(", "))
            }
            Self::WorkerStartHeld { lane, reason } => {
                write!(f, "cannot start lane {lane}: {reason}")
            }
            Self::OtherEngine {
                card,
                engines,
                unnamed,
            } => {
                let engine = |e: &EngineRow| format!("{} {} at {}", e.harness, e.model, e.effort);
                let claimed = engines
                    .claimed
                    .as_ref()
                    .map_or_else(|| "the lane's first engine".to_owned(), engine);
                write!(
                    f,
                    "{card} is to run on {claimed}, and this agent was started on {}. It ran nothing",
                    engine(&engines.started)
                )?;
                match unnamed {
                    true => write!(f, ". To start {card} on its own engine, give --card {card}"),
                    false => Ok(()),
                }
            }
            Self::UsageHeld { account, reason } => write!(f, "{account} held ({reason})"),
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
            Self::CloneSetup {
                repository,
                origin,
                why,
            } => write!(
                f,
                "could not prepare repository {repository} from {origin:?}: {why}"
            ),
            Self::StudyTable { name, .. } => write!(
                f,
                "{name}: invalid lane table. Give --lanes FILE in the planning checkout"
            ),
            Self::LanesOutsideCheckout { lanes, why } => write!(
                f,
                "the lane table {} must be in a Git checkout of the card files' repository, with an origin: {why}",
                lanes.display()
            ),
            Self::CardFile {
                reference,
                checkout,
                why,
            } => write!(
                f,
                "cannot read the repository of {reference} from the lane table's checkout {}: {why}",
                checkout.display()
            ),
            Self::NoCardForBase { lane, under } => {
                write!(
                    f,
                    "the API needs a base commit, but the queue of lane {lane} shows no claimable card"
                )?;
                match under {
                    Some(card) => write!(f, " under {card}, so nothing was claimed"),
                    None => f.write_str(", so nothing was claimed"),
                }
            }
            Self::BaseOriginMismatch {
                repository,
                base_origin,
                target_origin,
            } => write!(
                f,
                "repository {repository} maps to {target_origin:?}, but the claim's base came from {base_origin:?}"
            ),
            Self::NotInOrigin {
                commit,
                origin,
                why,
            } => {
                write!(f, "{commit} is not in {origin:?}: {why}")
            }
            Self::GivenBackTwice { lane, claims } => {
                let [first, second] = claims.as_ref();
                write!(
                    f,
                    "two claims in a row on {lane} ended without a submission: {first}; {second}. \
                     Something is wrong with this machine, not with the cards: mend it before you \
                     start cm work here again"
                )
            }
            Self::Stale(why) => write!(f, "stale: {why}"),
            Self::Unsent(why) => write!(f, "unsent: {why}"),
            Self::AnswerClaimMismatch { expected, claimed } => {
                write!(
                    f,
                    "asked to answer {expected}, but the launch claimed {claimed}"
                )
            }
            Self::Incompatible(reasons) => {
                f.write_str("this cm cannot read every answer the API can send: ")?;
                f.write_str(reasons.first().map_or("", String::as_str))?;
                match reasons.len() {
                    0 | 1 => Ok(()),
                    n => write!(f, " (and {} more)", n - 1),
                }
            }
            Self::Auth(failure) => failure.fmt(f),
            Self::Line(refused) => refused.fmt(f),
            Self::LineUncounted(why) => write!(f, "failed builds can't be counted here: {why}"),
            Self::LineStopped(stopped) => stopped.fmt(f),
            Self::ReplacementArgs => f.write_str(
                "give --file, --at and --on together for replace, and omit all three for other moves",
            ),
            Self::InProgress(busy) => busy.fmt(f),
            Self::NotReplaced(why) => why.fmt(f),
            Self::Unscanned(epochs) => {
                f.write_str("not every pair was recorded, and scanning again records the rest: ")?;
                let named: Vec<String> = epochs
                    .iter()
                    .map(|(epoch, why)| format!("epoch {epoch}: {why}"))
                    .collect();
                f.write_str(&named.join("; "))
            }
            Self::NotRepinned(cards) => write!(
                f,
                "the API refused {} of the re-pins, each printed with its refusal: {}",
                cards.len(),
                cards.join(" ")
            ),
            Self::Why(problems) => {
                f.write_str("the why was not sent: ")?;
                let named: Vec<String> = problems.iter().map(ToString::to_string).collect();
                f.write_str(&named.join("; "))
            }
            Self::Quota(problems) => {
                let named: Vec<String> = problems.iter().map(ToString::to_string).collect();
                f.write_str(&named.join("; "))
            }
            Self::ReloadUnanswered(why) => write!(
                f,
                "{why}\nThe reload may have gone on all the same. Before sending it again, see the \
                 login's state with: cm quota account list"
            ),
            Self::Registration {
                path,
                registered,
                why,
            } => {
                write!(f, "{path}: {why}\nalready registered: ")?;
                if registered.is_empty() {
                    f.write_str("none")
                } else {
                    f.write_str(&registered.join(", "))
                }
            }
            Self::ChildUnregistered { path, commit, why } => write!(
                f,
                "{why}\norigin's main holds {path} at {commit}, but the child's registration did not finish. \
                 If the file is right, run this again with --at {commit}. If it isn't, write the \
                 corrected card under a new id: a file on main is never edited"
            ),
            Self::Promises(problems) => {
                f.write_str("invalid promise declaration")?;
                for problem in problems {
                    write!(f, "\n  {problem}")?;
                }
                Ok(())
            }
            Self::PacketCard { card, why } => {
                write!(f, "the packet's card {card} was not read: {why}")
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
