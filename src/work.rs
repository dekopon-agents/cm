//! The work commands. Given `--worktree`, `claim` lays the worktree out for the card,
//! and the reports read the claim from `.cm/claim.json` there, do the Git and forge
//! work the report needs, clean up, and send it, again while the API gives no answer.
//! `work` is one worker start to finish: the claim, the worker's command, and the report.

pub(crate) mod answer;
pub(crate) mod dry;
pub(crate) mod ended;
mod merge;

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::api::{self, Client, types};
use crate::card_files::{self, CardFiles};
use crate::error::{DIRECT_GRANT, EngineMismatch, Error, GrantProblem};
use crate::git::{Oid, git};
use crate::harness::{self, Outcome, Ran};
use crate::id::{Id, same};
use crate::origins::Origins;
use crate::permissions::Line;
use crate::plan::{Remedy, call, with};
use crate::reason::{Decision, Flag, Reason, one_line};
use crate::review::trunk;
use crate::run::{self, WorkerPlan};
use crate::setup::{self, Outcome as Setup, Stage};
use crate::telemetry::{self, Failure, Reserved, Span};
use crate::worktree::{self, Checkout, ClaimFile, Place};
use crate::{Ctx, Out};
use types::{CardKind, RecipeKind};

const REUSE: &str = "If a Git operation is in progress, cm stops before claiming. It resets \
    scratch checkouts (preflight, review, ship) and keeps changes on the card's own branch. \
    In other checkouts, uncommitted changes or untracked files make cm give the claim back. \
    Neither refusal spends an attempt.";

#[derive(clap::Args)]
pub struct ClaimArgs {
    #[arg(long)]
    lane: Id,
    /// The launch a start recorded for this agent. Without it, a hand claim: cm makes a
    /// launch id, records the start with the work token, and prints the id.
    #[arg(long)]
    launch: Option<Id>,
    /// Take this card or a gate, bug or child card under it, in or out of turn.
    /// Required with --worktree.
    #[arg(long)]
    card: Option<Id>,
    /// The commit of the target repository the agent's checkout is at (without --worktree).
    #[arg(long, conflicts_with = "worktree")]
    base: Option<String>,
    #[arg(long, requires = "card", help = format!(
        "Put this worktree on the card's commit and lay out `.cm/` there. {REUSE}\n\
         Example: cm --epoch demo claim --lane build --card A --worktree ./checkout"
    ))]
    worktree: Option<PathBuf>,
    /// For a work card, work detached and commit straight to main. Requires a matching
    /// .cm-direct.toml on origin/main.
    #[arg(long, requires = "worktree")]
    direct: bool,
}

/// Which claim a report is for: the one `.cm/claim.json` in a worktree holds for a
/// launch, or one named outright.
#[derive(clap::Args, Default)]
pub struct Holder {
    #[arg(long, requires = "launch", conflicts_with_all = ["lane", "claim"])]
    worktree: Option<PathBuf>,
    /// Required with --worktree. With --claim, supply the launch ID for tracing
    /// when the original claim was made elsewhere.
    #[arg(long)]
    launch: Option<Id>,
    #[arg(long, requires = "claim")]
    lane: Option<Id>,
    #[arg(long, requires = "lane")]
    claim: Option<String>,
}

pub enum Held {
    Worktree {
        dir: PathBuf,
        file: Box<ClaimFile>,
    },
    Bare {
        epoch: Id,
        lane: Id,
        claim: String,
        launch: Option<Id>,
        card_kind: Option<CardKind>,
    },
}

impl Held {
    fn new(ctx: &Ctx, holder: &Holder) -> Result<Self, Error> {
        match (
            &holder.worktree,
            &holder.launch,
            &holder.lane,
            &holder.claim,
        ) {
            (Some(dir), Some(launch), None, None) => {
                crate::git::top(dir)?;
                worktree::waiting(dir)?;
                let file = ClaimFile::held(dir, launch)?;
                if ctx.epoch.as_ref().is_some_and(|e| *e != file.epoch) {
                    return Err(Error::Input(format!(
                        "the worktree's claim is in epoch {}",
                        file.epoch
                    )));
                }
                Ok(Self::Worktree {
                    dir: dir.clone(),
                    file: Box::new(file),
                })
            }
            (None, launch, Some(lane), Some(claim)) => {
                let epoch = ctx.epoch()?;
                let (saved, card_kind) = telemetry::recover(epoch, lane, claim)
                    .map_or((None, None), |(id, kind)| (Some(id), kind));
                Ok(Self::Bare {
                    epoch: epoch.clone(),
                    lane: lane.clone(),
                    claim: claim.clone(),
                    launch: launch.clone().or(saved),
                    card_kind,
                })
            }
            _ => Err(Error::Input(
                "name the claim: --worktree with --launch, or --lane with --claim".to_owned(),
            )),
        }
    }

    fn epoch(&self) -> &Id {
        match self {
            Self::Worktree { file, .. } => &file.epoch,
            Self::Bare { epoch, .. } => epoch,
        }
    }

    fn lane(&self) -> &Id {
        match self {
            Self::Worktree { file, .. } => &file.lane,
            Self::Bare { lane, .. } => lane,
        }
    }

    pub(crate) fn claim(&self) -> &str {
        match self {
            Self::Worktree { file, .. } => &file.claim,
            Self::Bare { claim, .. } => claim,
        }
    }

    async fn claimed_bug(&self) -> Result<Option<String>, Error> {
        match self {
            Self::Worktree { file, .. } => Ok(Some(file.card.clone())),
            Self::Bare {
                epoch, lane, claim, ..
            } => crate::line::claimed_bug(epoch, lane, claim).await,
        }
    }

    fn client(&self, signer: Signer) -> Result<Client, Error> {
        match signer {
            Signer::Lane => with(self.epoch(), self.lane()),
            Signer::Run => with(self.epoch(), "run"),
        }
    }

    async fn add_note(&self, note: String) -> Result<types::Written, Error> {
        let body = types::NoteBody { note };
        call!(
            self.client(Signer::Lane)?,
            add_note,
            self.epoch().as_str(),
            self.claim(),
            &body
        )
    }

    fn launch<'a>(&'a self, account: Option<&'a str>) -> telemetry::Launch<'a> {
        let (id, card, card_kind) = match self {
            Self::Worktree { file, .. } => (
                Some(file.launch.as_str()),
                Some(file.card.as_str()),
                Some(file.card_kind),
            ),
            Self::Bare {
                launch, card_kind, ..
            } => (launch.as_ref().map(Id::as_str), None, *card_kind),
        };
        telemetry::Launch {
            epoch: self.epoch().as_str(),
            id,
            card,
            card_kind,
            lane: self.lane().as_str(),
            account,
        }
    }
}

/// Whose token a report goes with: the lane's worker's, or the runner's, which may give
/// back a claim whose start it recorded. An unsent report keeps it, so it is sent again
/// with the same token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Signer {
    Lane,
    Run,
}

/// A report that ends the claim, whole: a submission keeps the files it adopts, to register
/// when the API answers `unregistered`.
#[derive(Serialize, Deserialize)]
#[serde(tag = "route", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Report {
    SubmitResult {
        body: types::ResultBody,
        files: Vec<Adopted>,
    },
    Release {
        body: types::ReleaseBody,
    },
    Ask {
        body: types::Closing,
    },
}

impl Report {
    pub(crate) fn result(body: types::ResultBody) -> Self {
        Self::SubmitResult {
            body,
            files: Vec::new(),
        }
    }

    pub(crate) fn release(types::Closing { reason, usage }: types::Closing) -> Self {
        Self::Release {
            body: types::ReleaseBody {
                reason: Some(reason),
                until: None,
                note: None,
                usage,
                setup: None,
            },
        }
    }

    pub(crate) fn wait(until: types::UntilBody, note: String, usage: Option<types::Usage>) -> Self {
        Self::Release {
            body: types::ReleaseBody {
                reason: None,
                setup: None,
                until: Some(until),
                note: Some(note),
                usage,
            },
        }
    }

    pub(crate) fn setup_release(reason: String, usage: Option<types::Usage>) -> Self {
        Self::Release {
            body: types::ReleaseBody {
                reason: Some(reason),
                until: None,
                note: None,
                usage,
                setup: Some(true),
            },
        }
    }

    /// Only a final refusal of the wait leaves us free to ask on the same claim.
    /// A lost reply can mean the release already succeeded.
    fn refused_wait(&self, error: &Error) -> Option<Self> {
        use types::ProblemPlainCode as Code;
        let (Self::Release { body }, Error::Refused(types::Problem::Plain(problem))) =
            (self, error)
        else {
            return None;
        };
        let until = body.until.as_ref()?;
        if matches!(
            problem.code,
            Code::NotHolder
                | Code::NoOpenClaim
                | Code::NoSuchClaim
                | Code::EpochClosed
                | Code::KeyReused
        ) {
            return None;
        }
        let note = body.note.as_deref()?;
        let reason = match until {
            // Older APIs reject the new fields. The loop recognizes the original ask verbatim.
            types::UntilBody::PullWord(_) if problem.code == Code::BadRequest => note.to_owned(),
            types::UntilBody::PullWord(_) => return None,
            types::UntilBody::WaitFor(_) => format!(
                "The API refused the wait ({}: {}). How should work continue? {note}",
                problem.code, problem.sentence
            ),
        };
        Some(Self::Ask {
            body: types::Closing {
                reason,
                usage: body.usage.clone(),
            },
        })
    }

    fn replaces(&self) -> bool {
        matches!(self, Self::SubmitResult {
            body: types::ResultBody::BugResult(bug), ..
        } if bug.result == Some(types::RemedyWord::Replace))
    }

    fn route(&self) -> &'static str {
        match self {
            Self::SubmitResult { .. } => "submit_result",
            Self::Release { .. } => "release",
            Self::Ask { .. } => "ask",
        }
    }

    /// Submissions, verdicts and bug results share a route. Name the answer the API refused.
    fn refusal(&self, problem: &types::Problem) -> String {
        let operation = match self {
            Self::SubmitResult { body, .. } => match body {
                types::ResultBody::Submission(_) => "submission".to_owned(),
                types::ResultBody::VerdictBody(body) => format!("verdict {}", body.verdict),
                types::ResultBody::BugResult(body) => match body.result {
                    Some(word) => format!("bug result {word}"),
                    None => "bug result".to_owned(),
                },
            },
            Self::Release { .. } | Self::Ask { .. } => self.route().to_owned(),
        };
        format!("the agent reported {operation}, and the API refused it: {problem}")
    }

    fn send<'a>(
        &'a self,
        held: &'a Held,
        signer: Signer,
        card: Option<&'a str>,
    ) -> Result<impl Future<Output = Result<types::Written, Error>> + 'a, Error> {
        let client = held.client(signer)?;
        let (epoch, claim) = (held.epoch().as_str(), held.claim());
        Ok(async move {
            match self {
                Self::SubmitResult { body, .. } => {
                    let send = async || call!(client, submit_result, epoch, claim, body);
                    if self.replaces() {
                        let bug = card.ok_or_else(|| {
                            Error::Input(
                                "Check which bug card the claim holds before replacing it."
                                    .to_owned(),
                            )
                        })?;
                        let subject = crate::line::bug_subject(bug).ok_or_else(|| {
                            Error::Input(format!("Use replace on a card's bug. Check {bug}."))
                        })?;
                        let work = crate::run::landing::subject(held.epoch(), &subject).await?;
                        let action = crate::run::landing::Action::BugClaim {
                            client: &client,
                            claim,
                        };
                        crate::run::landing::guard(held.epoch(), action, &[work], send).await
                    } else {
                        send().await
                    }
                }
                Self::Release { body } => call!(client, release, epoch, claim, body),
                Self::Ask { body } => call!(client, ask, epoch, claim, body),
            }
        })
    }
}

/// `.cm/unsent.json`: a report awaiting a final answer, with the claim and signer it goes with.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Unsent {
    signer: Signer,
    epoch: Id,
    lane: Id,
    claim: String,
    launch: Id,
    card: String,
    report: Report,
    /// The trace the report was first sent in, which every later send continues.
    #[serde(default, skip_serializing_if = "telemetry::Carrier::is_empty")]
    trace: telemetry::Carrier,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    card_kind: Option<CardKind>,
}

impl Unsent {
    fn read(dir: &Path) -> Result<Self, Error> {
        let path = dir.join(worktree::UNSENT);
        let text = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        let kept: Self = crate::strict::from_slice(&text)
            .map_err(|e| Error::Input(format!("{}: {e}", path.display())))?;
        if let Report::Release { body } = &kept.report {
            match (&body.reason, &body.setup, &body.until, &body.note) {
                (Some(_), _, None, None) => {}
                (None, None, Some(types::UntilBody::WaitFor(wait)), Some(note))
                    if harness::valid_wait(wait, note) => {}
                _ => {
                    return Err(Error::Input(format!(
                        "{}: a release needs either a reason or one wait with a note and no setup",
                        path.display()
                    )));
                }
            }
        }
        Ok(kept)
    }

    async fn resend(&mut self, dir: &Path, patience: Duration) -> Result<types::Written, Error> {
        let answer = self.send(patience).await;
        if let Err(error) = &answer
            && self.save_ask(dir, error)?
        {
            return self.send(patience).await;
        }
        answer
    }

    /// On both first delivery and resend, replace a refused wait before sending
    /// the ask. A restart after a lost ask receipt must resend only the ask.
    fn save_ask(&mut self, dir: &Path, error: &Error) -> Result<bool, Error> {
        let Some(ask) = self.report.refused_wait(error) else {
            return Ok(false);
        };
        let wait = std::mem::replace(&mut self.report, ask);
        if let Err(why) = setup::write(&dir.join(worktree::UNSENT), self) {
            self.report = wait;
            eprintln!("cm: {error}");
            return Err(why);
        }
        Ok(true)
    }

    /// Sends the report as it was kept, for up to `patience`. A receipt or an
    /// [`Error::Refused`] is the API's final answer. A landing stop also
    /// ends a replacement, with the reason for giving back the claim.
    async fn send(&self, patience: Duration) -> Result<types::Written, Error> {
        let held = Held::Bare {
            epoch: self.epoch.clone(),
            lane: self.lane.clone(),
            claim: self.claim.clone(),
            launch: Some(self.launch.clone()),
            card_kind: self.card_kind,
        };
        let launch = telemetry::Launch {
            card: Some(&self.card),
            ..held.launch(self.account.as_deref())
        };
        // The span is reserved inside the saved trace, so it continues that trace.
        let sent = async {
            let trace = Reserved::new();
            answered(&held, self.signer, &self.report, launch, &trace, patience).await
        };
        self.trace.scope(sent).await
    }

    /// Removes the report from `dir` once its answer is final.
    fn remove(dir: &Path) -> Result<(), Error> {
        let path = dir.join(worktree::UNSENT);
        std::fs::remove_file(&path).map_err(|e| Error::io(&path, e))
    }

    /// Writes the report beside its place, then publishes the synced file without replacing
    /// a prior report. A partial write does not stop the folder from being used again.
    fn keep(&self, dir: &Path) -> Result<PathBuf, Error> {
        let cm = dir.join(".cm");
        match std::fs::create_dir(&cm) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = std::fs::symlink_metadata(&cm).map_err(|e| Error::io(&cm, e))?;
                if !meta.is_dir() {
                    return Err(Error::Input(format!("{} is not a directory", cm.display())));
                }
            }
            Err(error) => return Err(Error::io(&cm, error)),
        }
        let path = dir.join(worktree::UNSENT);
        let part = path.with_extension(format!("json.cm-{}", std::process::id()));
        let text = serde_json::to_vec_pretty(self).map_err(|e| Error::Input(e.to_string()))?;
        let mut file = std::fs::File::create_new(&part).map_err(|e| Error::io(&part, e))?;
        let saved = std::io::Write::write_all(&mut file, &text)
            .and_then(|()| file.sync_all())
            .map_err(|e| Error::io(&part, e))
            .and_then(|()| std::fs::hard_link(&part, &path).map_err(|e| Error::io(&path, e)));
        if let Err(error) = std::fs::remove_file(&part) {
            eprintln!("cm: {}: {error}", part.display());
        }
        saved.map(|()| path)
    }
}

/// Says what a report that did not land leaves, for a person or the runner to record: the
/// card, and what a submission pushed or a release's reason. The first send and the resend
/// both print it, whatever stopped the report.
fn left(card: &str, report: &Report) {
    let said = match report {
        Report::SubmitResult {
            body: types::ResultBody::Submission(submission),
            ..
        } => match &submission.revision {
            types::RevisionBody::PullBody(pull) => format!(
                "{} is pushed, with the pull request {}",
                pull.head, pull.pull
            ),
            types::RevisionBody::CommitBody(commit) => format!("{} is on main", commit.commit),
        },
        Report::Release { body } => match &body.reason {
            Some(reason) => format!("the release's reason: {reason}"),
            None => "the branch was pushed before the wait".to_owned(),
        },
        Report::SubmitResult { .. } | Report::Ask { .. } => return,
    };
    eprintln!("cm: card {card}: {said}");
}

/// Sends `report` until the API answers it, each call for up to `patience`. A submission
/// naming adopted files the store was not given is answered `unregistered`, which the API
/// gives only to the card's open claim and which writes nothing: each file is registered under
/// the claim, and the same body is sent again. A registration refused `not_holder` means the
/// claim closed in between, perhaps on another finisher's same report, so the body is sent
/// once more then and its answer is the answer.
async fn answered(
    held: &Held,
    signer: Signer,
    report: &Report,
    launch: telemetry::Launch<'_>,
    trace: &Reserved,
    patience: Duration,
) -> Result<types::Written, Error> {
    use types::ProblemPlainCode as Code;
    // A refusal of the current grant says nothing about the report. Keep it
    // through remints, including on restart and explicit resend.
    let result = trace
        .scope(send_report(held, signer, report, patience, launch.card))
        .await
        .map_err(|error| match error {
            Error::Refused(types::Problem::Plain(problem))
                if matches!(
                    problem.code,
                    Code::WrongScope | Code::WrongEpoch | Code::WrongLane
                ) =>
            {
                Error::Token(types::Problem::Plain(problem))
            }
            other => other,
        });
    let card = launch.card.or(match &result {
        Ok(written) => match &written.receipt {
            types::Receipt::Released(receipt) => Some(receipt.card.as_str()),
            types::Receipt::Judged(receipt) => Some(receipt.card.as_str()),
            types::Receipt::Asked(receipt) => Some(receipt.card.as_str()),
            types::Receipt::Submitted(receipt) => Some(receipt.card.as_str()),
            _ => None,
        },
        Err(Error::Refused(types::Problem::ClaimClosed(closed))) => Some(closed.card.as_str()),
        Err(_) => None,
    });
    report.trace(trace, telemetry::Launch { card, ..launch }, result.is_ok());
    result
}

impl Report {
    fn trace(&self, reserved: &Reserved, launch: telemetry::Launch<'_>, success: bool) {
        let span = |name| reserved.span(name, launch);
        let trace = match self {
            Self::SubmitResult { body, .. } => match body {
                types::ResultBody::VerdictBody(body) => {
                    let trace = span("cm.verdict");
                    trace.verdict(body.verdict);
                    trace
                }
                types::ResultBody::Submission(body) => {
                    // Even a hand submission with no saved launch record
                    // identifies its piece as work.
                    let trace = reserved.span(
                        "cm.submit",
                        telemetry::Launch {
                            card_kind: launch.card_kind.or(Some(CardKind::Work)),
                            ..launch
                        },
                    );
                    trace.revision(&body.revision);
                    trace
                }
                types::ResultBody::BugResult(body) => {
                    let trace = span("cm.bug_result");
                    trace.revision(&body.revision);
                    if let Some(result) = body.result {
                        trace.text("cm.result", &result.to_string());
                    }
                    trace
                }
            },
            Self::Release { .. } => span("cm.release"),
            Self::Ask { .. } => span("cm.ask"),
        };
        if success {
            trace.outcome("sent");
        } else {
            trace.failed(Failure::Report);
        }
    }
}

async fn send_report(
    held: &Held,
    signer: Signer,
    report: &Report,
    patience: Duration,
    card: Option<&str>,
) -> Result<types::Written, Error> {
    let once = || api::within(Duration::ZERO..patience, || report.send(held, signer, card));
    let files = match report {
        Report::SubmitResult { files, .. } => files.as_slice(),
        Report::Release { .. } | Report::Ask { .. } => &[],
    };
    match once().await {
        Err(Error::Refused(types::Problem::Plain(problem)))
            if problem.code == types::ProblemPlainCode::Unregistered && !files.is_empty() =>
        {
            for adopted in files {
                let registered = api::within(Duration::ZERO..patience, || {
                    let work = held.client(Signer::Lane)?;
                    Ok(async move {
                        call!(
                            work,
                            register_revision,
                            adopted.kind,
                            adopted.id.as_str(),
                            Some(held.claim()),
                            &adopted.file
                        )
                    })
                })
                .await;
                match registered {
                    Err(Error::Refused(types::Problem::Plain(problem)))
                        if problem.code == types::ProblemPlainCode::NotHolder =>
                    {
                        break;
                    }
                    registered => registered?,
                };
            }
            once().await
        }
        sent => sent,
    }
}

/// Sends a report that ends the claim. In a worktree it cleans up first, and a report that
/// never got an answer is kept in `.cm/unsent.json`, whole.
pub(crate) async fn deliver(
    held: &Held,
    signer: Signer,
    report: Report,
) -> Result<types::Written, Error> {
    delivered(held, signer, report, Delivery::Hand).await
}

pub(crate) async fn deliver_ship(
    held: &Held,
    report: Report,
    card: &str,
) -> Result<types::Written, Error> {
    let launch = telemetry::Launch {
        card: Some(card),
        ..held.launch(None)
    };
    let trace = Reserved::new();
    let result = answered(held, Signer::Lane, &report, launch, &trace, api::patience()).await;
    if let Err(error) = &result
        && let Some(ask) = report.refused_wait(error)
    {
        eprintln!("cm run: ship: {error}, asking for the merge by hand");
        return answered(held, Signer::Lane, &ask, launch, &trace, api::patience()).await;
    }
    result
}

/// Keep the resolved bug across retries. A lost receipt may mean the
/// claim has already closed and cannot be found on the board again.
async fn bare(
    held: &Held,
    signer: Signer,
    report: &Report,
    card: Option<&str>,
) -> Result<types::Written, Error> {
    let account = telemetry::account();
    let launch = telemetry::Launch {
        card,
        ..held.launch(account.as_deref())
    };
    let trace = Reserved::new();
    answered(held, signer, report, launch, &trace, api::patience()).await
}

/// Workers keep reports through token and version errors too. A loop worker also
/// has a setup record beside which it can leave a final refusal.
enum Delivery<'a> {
    Hand,
    Worker(Option<&'a Path>),
}

/// [`deliver`], keeping a report according to who sends it.
async fn delivered(
    held: &Held,
    signer: Signer,
    report: Report,
    delivery: Delivery<'_>,
) -> Result<types::Written, Error> {
    let Held::Worktree { dir, file } = held else {
        return bare(held, signer, &report, None).await;
    };
    let site = ReportSite {
        dir: Some(dir),
        launch: &file.launch,
        card: &file.card,
    };
    delivered_in(held, signer, report, delivery, site).await
}

/// A launch can keep its release after cloning, even before checkout or packet layout.
struct ReportSite<'a> {
    dir: Option<&'a Path>,
    launch: &'a Id,
    card: &'a str,
}

async fn delivered_in(
    held: &Held,
    signer: Signer,
    report: Report,
    delivery: Delivery<'_>,
    site: ReportSite<'_>,
) -> Result<types::Written, Error> {
    let mut trace = Reserved::new();
    let mut unsent = Unsent {
        signer,
        epoch: held.epoch().clone(),
        lane: held.lane().clone(),
        claim: held.claim().to_owned(),
        launch: site.launch.clone(),
        card: site.card.to_owned(),
        report,
        trace: trace.carrier(),
        card_kind: held.launch(None).card_kind,
        account: telemetry::account(),
    };
    // A restart during the first call must find the wait and its usage.
    let saved = match (&unsent.report, site.dir) {
        (Report::Release { body }, Some(dir)) if body.until.is_some() => Some(unsent.keep(dir)?),
        _ => None,
    };
    let answer = loop {
        let launch = telemetry::Launch {
            card: Some(site.card),
            ..held.launch(unsent.account.as_deref())
        };
        let answer = answered(
            held,
            signer,
            &unsent.report,
            launch,
            &trace,
            api::patience(),
        )
        .await;
        if let (Err(error), Some(dir)) = (&answer, site.dir)
            && unsent.save_ask(dir, error)?
        {
            trace = Reserved::new();
            continue;
        }
        break answer;
    };
    let Some(dir) = site.dir else {
        return answer;
    };
    if let Err(error) = &answer {
        left(site.card, &unsent.report);
        if let (Delivery::Worker(Some(status)), Error::Refused(problem)) = (&delivery, error)
            && let Err(why) = setup::write(&setup::refusal(status), &unsent.report.refusal(problem))
        {
            eprintln!("cm work: could not record the report refusal: {why}");
        }
    }
    let error = match answer {
        Ok(_) | Err(Error::Refused(_)) => {
            if saved.is_some() {
                Unsent::remove(dir)?;
            }
            return answer;
        }
        Err(error) => error,
    };
    // A forge call while checking a replacement can fail before the API
    // has a final answer. Preserve the completed result for the next pass.
    let check_failed = unsent.report.replaces() && matches!(error, Error::Tool { .. });
    let keep = match delivery {
        Delivery::Hand => error.retried(),
        Delivery::Worker(_) => error.unfinal(),
    };
    if saved.is_none() && !keep && !check_failed {
        return Err(error);
    }
    eprintln!("cm: {error}");
    let path = match saved {
        Some(path) => path,
        None => unsent.keep(dir)?,
    };
    Err(Error::Unsent(format!(
        "{} got no final answer; kept in {}",
        unsent.report.route(),
        path.display()
    )))
}

fn usage(text: &Option<String>) -> Result<Option<types::Usage>, Error> {
    let Some(text) = text else {
        return Ok(None);
    };
    let parts: Vec<&str> = text.split('/').collect();
    let number = |p: &str| p.parse::<u64>().ok();
    match parts.as_slice() {
        [input, cached, output] => match (number(input), number(cached), number(output)) {
            (Some(input_tokens), Some(cached_input_tokens), Some(output_tokens)) => {
                Ok(Some(types::Usage {
                    input_tokens,
                    cached_input_tokens,
                    output_tokens,
                }))
            }
            _ => Err(Error::Input(format!("--usage {text}: three whole numbers"))),
        },
        _ => Err(Error::Input(format!(
            "--usage {text}: <input>/<cached input>/<output>"
        ))),
    }
}

pub async fn claim(ctx: &Ctx, mut args: ClaimArgs) -> Result<(), Error> {
    if same(args.lane.as_str(), worktree::MERGE) {
        return Err(Error::MergeNeedsLoop);
    }
    let launch = Launch::resolve(args.launch.take())?;
    let taken = take(ctx, &args, &launch, Take::Claim, None, None, &[]).await?;
    if let Some(types::ClaimReply::Claimed(claimed)) = &taken.reply {
        telemetry::remember(
            ctx.epoch()?,
            &args.lane,
            &claimed.claim,
            &taken.launch,
            claimed.card_kind,
        );
    }
    taken.show(ctx, Out::Stdout, &args.lane, args.card.as_ref())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectGrant {
    repository: String,
    /// The workflows whose runs a direct ship waits for.
    #[serde(default)]
    pub(crate) workflows: Vec<String>,
    #[serde(default)]
    pub(crate) one_at_a_time: bool,
    #[serde(default)]
    by_hand: Vec<String>,
}

impl DirectGrant {
    /// Only changes on the head's side count. A rename is a deletion and
    /// an addition so either name can require the maintainer's merge.
    pub(crate) fn by_hand(
        &self,
        dir: &Path,
        main: &Oid,
        head: &Oid,
    ) -> Result<Option<String>, Error> {
        use std::os::unix::ffi::OsStrExt;

        if self.by_hand.is_empty() {
            return Ok(None);
        }
        let changed = crate::git::bytes(
            dir,
            &[
                "diff",
                "--merge-base",
                "--name-only",
                "-z",
                "--no-renames",
                "--no-relative",
                "--ignore-submodules=none",
                main.as_str(),
                head.as_str(),
                "--",
            ],
        )?;
        let paths: Vec<_> = changed
            .split(|b| *b == 0)
            .filter(|path| {
                !path.is_empty()
                    && self.by_hand.iter().any(|entry| {
                        *path == entry.as_bytes()
                            || (entry.ends_with('/') && path.starts_with(entry.as_bytes()))
                    })
            })
            .map(|path| format!("{:?}", std::ffi::OsStr::from_bytes(path)))
            .collect();
        Ok((!paths.is_empty()).then(|| paths.join(", ")))
    }
}

fn direct_target(file: &ClaimFile) -> Result<&types::Target, Error> {
    file.target.as_ref().ok_or_else(|| Error::BadReply {
        operation: "claim",
        why: "a direct work card's claim names no target".to_owned(),
    })
}

/// Read the grant from the fetched commit's root, before trusting the worktree or its changes.
pub(crate) fn direct_grant(dir: &Path, repository: &str, main: &Oid) -> Result<DirectGrant, Error> {
    let refusal = |why| Error::DirectGrant {
        repository: repository.to_owned(),
        why,
    };
    let unreadable = |error| refusal(GrantProblem::Read(Box::new(error)));
    let entry = crate::git::literal(
        dir,
        &[
            "ls-tree",
            "--full-tree",
            "--format=%(objectmode)",
            main.as_str(),
            "--",
            DIRECT_GRANT,
        ],
    )
    .map_err(unreadable)?;
    if !matches!(entry.as_slice(), b"100644\n" | b"100755\n") {
        return Err(refusal(GrantProblem::Missing));
    }
    let text = crate::git::bytes(
        dir,
        &["cat-file", "blob", &format!("{main}:{DIRECT_GRANT}")],
    )
    .map_err(unreadable)?;
    let grant: DirectGrant =
        toml::from_slice(&text).map_err(|error| refusal(GrantProblem::Invalid(Box::new(error))))?;
    if grant.repository != repository {
        return Err(refusal(GrantProblem::OtherRepository(grant.repository)));
    }
    Ok(grant)
}

fn direct_setup(dir: &Path, target: &types::Target) -> Result<Oid, Preparation> {
    let main = crate::git::main_tip(dir);
    let failure = if main.is_err() {
        Preparation::Setup
    } else {
        Preparation::Verify
    };
    let main = main.and_then(|main| {
        direct_grant(dir, &target.repository, &main)?;
        Ok(main)
    });
    let pull = target.pull.map(|pull| Error::DirectPull {
        repository: target.repository.clone(),
        pull,
    });
    match (main, pull, worktree::direct_destination(dir)) {
        (Ok(main), None, Ok(())) => Ok(main),
        (main, pull, destination) => Err(failure(Error::DirectSetup(
            [main.err(), pull, destination.err()]
                .into_iter()
                .flatten()
                .collect(),
        ))),
    }
}

enum Launch {
    Recorded(Id),
    New(Id),
}

impl Launch {
    fn resolve(given: Option<Id>) -> Result<Self, Error> {
        match given {
            Some(id) => Ok(Self::Recorded(id)),
            None => Id::random()
                .map(Self::New)
                .map_err(|error| Error::Input(format!("no randomness: {error}"))),
        }
    }

    fn id(&self) -> &Id {
        match self {
            Self::Recorded(id) | Self::New(id) => id,
        }
    }

    async fn record(&self, epoch: &Id, lane: &Id, mode: Take<'_>) -> Result<(), Error> {
        let Self::New(launch) = self else {
            return Ok(());
        };
        let body = types::StartBody {
            launch: launch.to_string(),
        };
        let (mut gate, retry) = match mode {
            Take::ConfiguredWorker {
                plan,
                retry,
                history,
            } => {
                let mut logins = history.take();
                let gate = plan.start_gate(epoch, lane, &mut logins).await;
                history.replace(logins);
                (gate?, Some(retry))
            }
            _ => (None, None),
        };
        let mut first = true;
        let started = api::patiently(|| {
            let work = with(epoch, lane)?;
            let body = &body;
            let first = std::mem::replace(&mut first, false);
            let gate = gate.take();
            Ok(async move {
                if first {
                    if let Some(retry) = retry {
                        eprintln!("cm: starting launch {launch}. To retry a recorded start:\n{retry}");
                    } else {
                        eprintln!(
                            "cm: starting launch {launch}. To retry a recorded start, repeat with --launch {launch}"
                        );
                    }
                }
                // Client setup and terminal output can block. Authorize only once, just
                // before dispatch, so a lost reply can retry the same start after expiry.
                if let Some(gate) = gate {
                    gate.check(lane)?;
                }
                call!(work, record_start, epoch.as_str(), lane.as_str(), body)
            })
        })
        .await?;
        if !same(&started.launch, launch.as_str()) || !same(&started.lane, lane.as_str()) {
            return Err(Error::BadReply {
                operation: "record_start",
                why: format!(
                    "confirmed launch {} on lane {}, expected {launch} on {lane}",
                    started.launch, started.lane
                ),
            });
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Take<'a> {
    Claim,
    LoopWorker(&'a WorkerPlan),
    ExplicitWorker(&'a WorkerPlan),
    ConfiguredWorker {
        plan: &'a WorkerPlan,
        retry: &'a str,
        history: &'a RefCell<run::Logins>,
    },
}

impl Take<'_> {
    fn manual(self) -> bool {
        matches!(
            self,
            Self::ExplicitWorker(_) | Self::ConfiguredWorker { .. }
        )
    }

    fn clone_into(
        self,
        dir: &Path,
        origin: &str,
        reference: Option<&Path>,
    ) -> Result<Option<worktree::NewClone>, Error> {
        if self.manual() {
            // Leave the checkout empty until direct work has verified its grant.
            worktree::clone_for_work(dir, origin, None).map(Some)
        } else {
            crate::git::clone_into(dir, origin, reference).map(|()| None)
        }
    }
}

pub(crate) enum WorkerClone {
    AfterClaim(CloneOrigins),
    /// The clone is there, made from `origin`, and its claim may have been answered.
    Pending {
        origins: CloneOrigins,
        origin: String,
    },
}

/// The validated origins for this launch. The loop passes these to its own executable.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct CloneOrigins {
    pub(crate) origins: Origins,
    /// The lane table. The card files are read from the checkout it is in.
    pub(crate) lanes: PathBuf,
}

impl CloneOrigins {
    /// Boxed, so the worker's arguments stay small beside the other commands.
    fn parse(arg: &str) -> Result<Box<Self>, serde_json::Error> {
        serde_json::from_str(arg)
    }

    fn repository(&self, name: &str) -> Destination {
        Destination {
            repository: name.to_owned(),
            origin: self.origins.of(name),
        }
    }

    fn card_files(&self) -> Result<Destination, Error> {
        Ok(Destination {
            repository: "holding the card files".to_owned(),
            origin: CardFiles::beside(&self.lanes)?.origin,
        })
    }

    /// The target, or the card files for a claim with none and for a review of a `replace`.
    async fn destination(
        &self,
        epoch: &Id,
        claimed: &types::ClaimReplyClaimed,
    ) -> Result<Destination, Error> {
        match &claimed.target {
            Some(target) if !reviews_replace(epoch, claimed).await? => {
                Ok(self.repository(&target.repository))
            }
            _ => self.card_files(),
        }
    }
}

/// Where a claim's worktree is cloned from.
struct Destination {
    repository: String,
    origin: String,
}

impl Destination {
    fn check_base(&self, base_origin: &str) -> Result<(), Error> {
        if self.origin == base_origin {
            return Ok(());
        }
        Err(Error::BaseOriginMismatch {
            repository: self.repository.clone(),
            base_origin: worktree::uncredentialed(base_origin),
            target_origin: worktree::uncredentialed(&self.origin),
        })
    }

    fn unprepared(&self, why: Error) -> Error {
        worktree::unprepared(&self.repository, &self.origin)(why)
    }
}

struct ClaimRequest<'a> {
    epoch: &'a Id,
    lane: &'a Id,
    launch: &'a Id,
    card: Option<&'a Id>,
    /// The worker's, none for a bare claim. A manual one's account is picked only as its
    /// first request is sent.
    plan: Option<&'a WorkerPlan>,
    trace: telemetry::Claim,
    resume: Option<&'a WorkerPlan>,
    status: Option<&'a Path>,
    marker: Option<PathBuf>,
}

impl Drop for ClaimRequest<'_> {
    fn drop(&mut self) {
        if let Some(marker) = &self.marker
            && let Err(error) = std::fs::remove_file(marker)
        {
            eprintln!("cm: could not clear {}: {error}", marker.display());
        }
    }
}

enum CheckoutTip {
    BeforeClaim(Oid),
    AfterClaim(Oid),
}

impl ClaimRequest<'_> {
    async fn send(
        &mut self,
        base: Option<String>,
        fresh: Option<worktree::NewClone>,
    ) -> Result<Option<types::ClaimReply>, Halt> {
        let body = types::ClaimBody {
            base,
            card: self.card.map(Id::to_string),
            launch: self.launch.to_string(),
        };
        // A recorded launch has no start request. Authorize only its first claim
        // send, after client setup, even if the reply is lost.
        let (epoch, lane) = (self.epoch, self.lane);
        let mut gate = match self.resume.take() {
            Some(plan) => Some(
                plan.start_gate(epoch, lane, &mut run::Logins::default())
                    .await,
            ),
            None => None,
        };
        let reply = self
            .trace
            .scope(api::patiently(|| {
                let work = with(epoch, lane)?;
                let body = &body;
                let gate = gate.take();
                Ok(async move {
                    if let Some(gate) = gate
                        && let Some(permission) = gate?
                    {
                        permission.check(lane)?;
                    }
                    call!(work, claim, epoch.as_str(), lane.as_str(), body)
                })
            }))
            .await;
        let account = self
            .plan
            .and_then(WorkerPlan::configured_account)
            .or_else(telemetry::account);
        self.trace.answered(
            telemetry::Launch {
                epoch: epoch.as_str(),
                id: Some(self.launch.as_str()),
                card: None,
                card_kind: None,
                lane: lane.as_str(),
                account: account.as_deref(),
            },
            body.card.as_deref(),
            &reply,
        );
        let reply = match reply {
            Err(Error::Refused(types::Problem::Plain(problem)))
                if problem.code == types::ProblemPlainCode::NothingClaimable =>
            {
                Ok(None)
            }
            reply => reply.map(Some),
        };
        // Let later starts claim while this worker clones and checks out.
        // A no_base refusal is still in flight until the second send.
        match &reply {
            Ok(Some(types::ClaimReply::Claimed(_))) => {
                if let Some(marker) = self.status.map(setup::claimed) {
                    match std::fs::File::create_new(&marker) {
                        Ok(_) => self.marker = Some(marker),
                        Err(error) => eprintln!(
                            "cm: could not signal the claim for {}: {error}",
                            self.launch
                        ),
                    }
                }
            }
            Ok(None | Some(types::ClaimReply::Capped(_))) => {
                setup::publish(self.status, &Setup::Unclaimed)
            }
            Err(_) => {}
        }
        // Every claim but the ship script's comes in here, so a check card, which only that
        // script judges, is given back before any clone, checkout or worker, even on a
        // repeated claim.
        let check = match &reply {
            Ok(Some(types::ClaimReply::Claimed(claimed)))
                if claimed.card_kind == CardKind::Check =>
            {
                Some(claimed)
            }
            _ => None,
        };
        // The card's model may have changed since this worker's engine was chosen.
        let other = match &reply {
            Ok(Some(types::ClaimReply::Claimed(claimed))) if check.is_none() => self
                .plan
                .and_then(|plan| plan.other_engine(claimed.engine.as_ref()))
                .map(|engines| (claimed, engines)),
            _ => None,
        };
        // An unanswered request may have acquired a claim.
        if let Some(clone) = fresh
            && (check.is_some()
                || other.is_some()
                || matches!(
                    reply,
                    Ok(None | Some(types::ClaimReply::Capped(_)))
                        | Err(Error::WorkerStartHeld { .. })
                ))
        {
            clone.discard();
        }
        if let Some(claimed) = check {
            return self.refuse_check(claimed).await;
        }
        if let Some((claimed, engines)) = other {
            return self.refuse_engine(claimed, engines).await;
        }
        Ok(reply?)
    }

    /// Gives back a claim to be started on another engine than this worker's, as a setup
    /// failure, which spends no attempt.
    async fn refuse_engine(
        &self,
        claimed: &types::ClaimReplyClaimed,
        engines: EngineMismatch,
    ) -> Result<Option<types::ClaimReply>, Halt> {
        let error = Error::OtherEngine {
            card: claimed.card.clone(),
            engines: Box::new(engines),
            // A caller that named this card has its model read again by the same command.
            unnamed: self
                .card
                .is_none_or(|card| !same(card.as_str(), &claimed.card)),
        };
        eprintln!("cm: claim {}: {error}", claimed.claim);
        setup::publish(self.status, &Setup::failed(Stage::AfterClaim, &error));
        let site = ReportSite {
            dir: None,
            launch: self.launch,
            card: &claimed.card,
        };
        stopped(
            (&self.held(claimed), &claimed.card),
            error,
            Stop::Setup(site),
        )
        .await
    }

    fn held(&self, claimed: &types::ClaimReplyClaimed) -> Held {
        Held::Bare {
            epoch: self.epoch.clone(),
            lane: self.lane.clone(),
            claim: claimed.claim.clone(),
            launch: Some(self.launch.clone()),
            card_kind: Some(claimed.card_kind),
        }
    }

    /// Gives back a check card's claim, saying why, and fails with the refusal.
    async fn refuse_check(
        &self,
        claimed: &types::ClaimReplyClaimed,
    ) -> Result<Option<types::ClaimReply>, Halt> {
        let error = worktree::no_check_worker();
        eprintln!("cm: claim {}: {error}", claimed.claim);
        setup::publish(self.status, &Setup::failed(Stage::AfterClaim, &error));
        stopped(
            (&self.held(claimed), &claimed.card),
            error,
            Stop::Work(None),
        )
        .await
    }

    /// The card this claim takes if sent now. One that names a card can be given another under
    /// it, of another repository: the first claimable in the lane's order.
    async fn next_card(&self) -> Result<Id, Error> {
        let queue = crate::adjudicate::lane_queue(self.epoch, self.lane.as_str()).await?;
        for row in queue.cards.iter().filter(|row| row.claimable) {
            let card = linked(&row.card, "get_queue")?;
            let taken = match self.card {
                Some(named) => is_under(self.epoch, &card, named).await?,
                None => true,
            };
            if taken {
                return Ok(card);
            }
        }
        Err(Error::NoCardForBase {
            lane: self.lane.clone(),
            under: self.card.cloned(),
        })
    }

    /// The origin of the repository a claim's base must come from: the one the card's file
    /// names, or for a gate or bug card the file of the card it is about.
    async fn base_origin(&self, origins: &CloneOrigins) -> Result<Destination, Error> {
        let mut card = self.next_card().await?;
        loop {
            let view = crate::plan::view(self.epoch, &card).await?;
            if let types::RoleView::WorkView(work) = &view.detail.role {
                let repository =
                    card_files::repository(&origins.lanes, self.epoch, &card, &work.file)?;
                return Ok(origins.repository(&repository));
            }
            if reads_replace(&view.detail.role) {
                return origins.card_files();
            }
            let subject = view.line.subject.ok_or_else(|| Error::BadReply {
                operation: "get_card",
                why: format!(
                    "{card} is about no card, so no file names the repository its base comes from"
                ),
            })?;
            card = linked(&subject, "get_card")?;
        }
    }

    /// Claims without a base, and only if the API needs one, clones the card's repository and
    /// claims with its main. Keep the origin with the tip we sent so the claim's actual target
    /// is checked against the clone, even if the subject changed meanwhile.
    async fn send_for_clone(
        &mut self,
        dir: &Path,
        origins: &CloneOrigins,
        mode: Take<'_>,
    ) -> Result<(Option<types::ClaimReply>, Option<(String, Oid)>), Halt> {
        match self.send(None, None).await {
            // The refusal wrote nothing. Keep the launch and claim again with a client base.
            Err(Halt::Error(Error::Refused(types::Problem::Plain(problem))))
                if problem.code == types::ProblemPlainCode::NoBase =>
            {
                eprintln!(
                    "cm: launch {}: {}; claiming again with main of the card's repository",
                    self.launch,
                    types::Problem::Plain(problem)
                );
            }
            reply => return Ok((reply?, None)),
        }
        let origin = api::patiently(|| Ok(self.base_origin(origins))).await;
        let cloned = origin.and_then(|from| {
            let origin = &from.origin;
            let made = mode
                .clone_into(dir, origin, origins.origins.references.of(origin))
                .and_then(|fresh| Ok((ready_tip(dir)?, fresh)));
            let (main, fresh) = made.map_err(|why| from.unprepared(why))?;
            Ok((from.origin, main, fresh))
        });
        let (origin, main, fresh) = cloned.inspect_err(|error| {
            setup::publish(self.status, &Setup::failed(Stage::BeforeClaim, error));
        })?;
        let reply = self.send(Some(main.to_string()), fresh).await?;
        Ok((reply, Some((origin, main))))
    }

    async fn claim_then_clone(
        &mut self,
        dir: &Path,
        origins: &CloneOrigins,
        mode: Take<'_>,
    ) -> Result<(Option<types::ClaimReply>, Option<CheckoutTip>), Halt> {
        let (reply, client_tip) = self.send_for_clone(dir, origins, mode).await?;
        let Some(types::ClaimReply::Claimed(claimed)) = &reply else {
            return Ok((reply, None));
        };
        let prepared = match origins.destination(self.epoch, claimed).await {
            Err(why) => Err((why, client_tip.is_some().then_some(dir))),
            Ok(destination) => {
                let origin = destination.origin.as_str();
                match client_tip {
                    Some((base_origin, main)) => destination
                        .check_base(&base_origin)
                        .map(|()| CheckoutTip::BeforeClaim(main))
                        .map_err(|why| (why, Some(dir))),
                    None => match clone_after_claim(dir, origins, origin, mode) {
                        Ok(()) => ready_tip(dir)
                            .map(CheckoutTip::AfterClaim)
                            .map_err(|why| (destination.unprepared(why), Some(dir))),
                        Err((why, site)) => Err((destination.unprepared(why), site)),
                    },
                }
            }
        };
        match prepared {
            Ok(main) => Ok((reply, Some(main))),
            Err((error, cloned)) => {
                eprintln!("cm: claim {}: {error}", claimed.claim);
                setup::publish(self.status, &Setup::failed(Stage::AfterClaim, &error));
                let held = self.held(claimed);
                let site = ReportSite {
                    dir: cloned,
                    launch: self.launch,
                    card: &claimed.card,
                };
                stopped((&held, &claimed.card), error, Stop::Setup(site)).await
            }
        }
    }
}

/// A card's id as an answer names it.
fn linked(card: &str, operation: &'static str) -> Result<Id, Error> {
    card.parse()
        .map_err(|why| Error::BadReply { operation, why })
}

/// Whether `card` is `named`, or a gate, bug or child card under it.
async fn is_under(epoch: &Id, card: &Id, named: &Id) -> Result<bool, Error> {
    let mut pending = vec![card.clone()];
    let mut seen = Vec::new();
    while let Some(card) = pending.pop() {
        if same(card.as_str(), named.as_str()) {
            return Ok(true);
        }
        if seen.contains(&card) {
            continue;
        }
        let line = crate::plan::view(epoch, &card).await?.line;
        for above in line.subject.iter().chain(&line.parent) {
            pending.push(linked(above, "get_card")?);
        }
        seen.push(card);
    }
    Ok(false)
}

/// Whether a claim reviews a bug card's `replace`. Its commit holds the successor's card
/// file, so it is in the card files' repository, not the card's. Only a review judging a commit
/// can be one, and only such a claim reads its card to tell.
async fn reviews_replace(epoch: &Id, claimed: &types::ClaimReplyClaimed) -> Result<bool, Error> {
    if claimed.card_kind != CardKind::Review
        || !matches!(claimed.judges, Some(types::RevisionBody::CommitBody(_)))
    {
        return Ok(false);
    }
    let card = linked(&claimed.card, "claim")?;
    let seen = api::patiently(|| Ok(crate::plan::view(epoch, &card))).await?;
    Ok(reads_replace(&seen.detail.role))
}

fn reads_replace(role: &types::RoleView) -> bool {
    matches!(
        role,
        types::RoleView::AfterView(after) if matches!(
            &after.read,
            types::ReadView::Result(read) if read.result == Some(types::RemedyWord::Replace)
        )
    )
}

/// Git can leave a clone when it fails to check out files. Only use a directory
/// that appeared at this launch's path during the clone, without following links.
fn clone_after_claim<'a>(
    dir: &'a Path,
    origins: &CloneOrigins,
    origin: &str,
    mode: Take<'_>,
) -> Result<(), (Error, Option<&'a Path>)> {
    if let Take::LoopWorker(_) = mode {
        let reference = origins.origins.references.of(origin);
        return worktree::clone_claimed(dir, origin, reference)
            .map_err(|(error, kept)| (error, kept.then_some(dir)));
    }
    let metadata = || {
        match dir.symlink_metadata() {
            Ok(meta) => Ok(Some(meta)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(Error::io(dir, error)),
        }
        .inspect_err(|error| eprintln!("cm: could not inspect the launch directory: {error}"))
    };
    let fresh = matches!(metadata(), Ok(None));
    let cloned = mode.clone_into(dir, origin, None);
    cloned.map(drop).map_err(|error| {
        let safe = fresh && matches!(metadata(), Ok(Some(meta)) if meta.is_dir());
        (error, safe.then_some(dir))
    })
}

fn ready_tip(dir: &Path) -> Result<Oid, Error> {
    worktree::ready(dir)?;
    crate::git::main_tip(dir)
}

struct Taken {
    merge_tip: Option<Oid>,
    launch: Id,
    reply: Option<types::ClaimReply>,
}

impl Taken {
    fn show(&self, ctx: &Ctx, out: Out, lane: &Id, card: Option<&Id>) -> Result<(), Error> {
        let launch = &self.launch;
        match &self.reply {
            None => ctx.show_on(
                out,
                &serde_json::json!({"claimed": null, "launch": launch}),
                || match card {
                    Some(card) => {
                        format!("nothing claimable for {card} or its descendants on {lane}")
                    }
                    None => format!("nothing claimable on {lane}"),
                },
            ),
            Some(types::ClaimReply::Capped(capped)) => ctx.show_on(out, capped, || {
                format!(
                    "nothing claimed: only cards at their attempt cap, filed {}",
                    capped.bugs.join(" ")
                )
            }),
            Some(types::ClaimReply::Claimed(claimed)) => ctx.show_on(
                out,
                &serde_json::json!({"claimed": claimed, "launch": launch}),
                || {
                    format!(
                        "claimed {} (generation {}) as {}, launch {launch}{}",
                        claimed.card,
                        claimed.generation,
                        claimed.claim,
                        claimed
                            .lease_until
                            .map_or(String::new(), |end| format!(", lease until {end}"))
                    )
                },
            ),
        }
    }
}

/// Steps 1 to 4: claims, and given a worktree puts it on the card's commit and lays out
/// `.cm/` there, giving the claim back if it cannot.
async fn take(
    ctx: &Ctx,
    args: &ClaimArgs,
    launch: &Launch,
    mode: Take<'_>,
    origins: Option<&CloneOrigins>,
    status: Option<&Path>,
    attempt_roots: &[PathBuf],
) -> Result<Taken, Halt> {
    let epoch = ctx.epoch()?;
    let worker = !matches!(mode, Take::Claim);
    let manual = mode.manual();
    let origins = match mode {
        Take::ConfiguredWorker { plan, .. } => match &plan.clone {
            Some(WorkerClone::AfterClaim(origins)) => Some(origins),
            Some(WorkerClone::Pending { .. }) => None,
            None => origins,
        },
        _ => origins,
    };
    let clone = args.worktree.as_deref().zip(origins);
    let existing = args.worktree.as_deref().filter(|_| clone.is_none());
    let before_claim = |error: &Error| {
        setup::publish(status, &Setup::failed(Stage::BeforeClaim, error));
    };
    let pending_checkout = match existing {
        Some(dir) => worktree::ready(dir).inspect_err(before_claim)?,
        None => manual && clone.is_some(),
    };
    // Both a printed retry and a hand claim can reach a pending clone while
    // its creator can still discard it. Lock before sending a start or claim.
    let _pending_lock = existing
        .filter(|_| pending_checkout && !matches!(mode, Take::LoopWorker(_)))
        .map(worktree::lock_pending)
        .transpose()?;
    let pending = worker && pending_checkout;
    let main_tip = || {
        existing
            .map(crate::git::main_tip)
            .transpose()
            .inspect_err(before_claim)
    };
    let mut tip = if manual { None } else { main_tip()? };
    let start = if let Launch::New(_) = launch {
        let trace = Reserved::new();
        trace.scope(launch.record(epoch, &args.lane, mode)).await?;
        Some(telemetry::Start::finished(&trace))
    } else if matches!(mode, Take::LoopWorker(_)) {
        telemetry::Start::inherited()
    } else {
        None
    };
    if manual {
        tip = main_tip()?;
    }
    let plan = match mode {
        Take::ConfiguredWorker { plan, .. }
        | Take::ExplicitWorker(plan)
        | Take::LoopWorker(plan) => Some(plan),
        Take::Claim => None,
    };
    let resume = plan.filter(|_| matches!(launch, Launch::Recorded(_)));
    let launch = launch.id();
    let mut request = ClaimRequest {
        trace: telemetry::Claim::new(start),
        resume,
        status,
        marker: None,
        epoch,
        lane: &args.lane,
        launch,
        card: args.card.as_ref(),
        plan,
    };
    let acquired = match clone {
        Some((dir, origins)) => request.claim_then_clone(dir, origins, mode).await,
        None => {
            let base = tip
                .as_ref()
                .map(Oid::to_string)
                .or_else(|| args.base.clone());
            request
                .send(base, None)
                .await
                .map(|reply| (reply, tip.map(CheckoutTip::BeforeClaim)))
        }
    };
    let (reply, tip) = acquired?;
    let mut merge_tip = None;
    if let (Some(types::ClaimReply::Claimed(claimed)), Some(dir), Some(tip)) =
        (&reply, &args.worktree, tip)
    {
        let (main, claimed_before_clone) = match tip {
            CheckoutTip::BeforeClaim(main) => (main, false),
            CheckoutTip::AfterClaim(main) => (main, true),
        };
        let laid = match ClaimFile::read(dir) {
            Ok(file) if file.claim == claimed.claim => Some(file),
            Ok(_) => None,
            Err(Error::Io { why, .. }) if why.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                eprintln!("cm: reading the earlier claim: {error}");
                None
            }
        };
        let already_laid = laid.is_some();
        let mut file = laid.unwrap_or_else(|| ClaimFile {
            epoch: epoch.clone(),
            lane: args.lane.clone(),
            launch: launch.clone(),
            reap: Vec::new(),
            tip: main.clone(),
            direct: args.direct,
            card: claimed.card.clone(),
            claim: claimed.claim.clone(),
            card_kind: claimed.card_kind,
            generation: claimed.generation,
            lease_until: claimed.lease_until,
            target: claimed.target.clone(),
            judges: claimed.judges.clone(),
            pins: claimed.pins.clone(),
            // A retry can find the clone before its claim file was written.
            preflight_at_tip: (claimed_before_clone || (manual && pending && claimed.repeated))
                && claimed.card_kind == CardKind::Preflight
                && claimed
                    .target
                    .as_ref()
                    .is_some_and(|target| target.base.is_none()),
        });
        // Laid out for this claim already, so a worker may be in it: never set up again, and
        // never give it back for a packet there that is not the claim's.
        let (packet, hash) = (claimed.packet.as_deref().unwrap_or_default(), &claimed.hash);
        if already_laid {
            let held = dir.join(worktree::PACKET);
            let text = std::fs::read_to_string(&held).map_err(|e| Error::io(&held, e))?;
            handed(&text, hash, &held.display().to_string())?;
        }
        // Verify both an interrupted clone and one made for a client base,
        // whose claim may have reached the API before its reply was lost.
        let cloned = match mode {
            Take::ConfiguredWorker { plan, .. } if !already_laid => match &plan.clone {
                Some(WorkerClone::Pending { origins, origin }) => origins
                    .destination(epoch, claimed)
                    .await
                    .and_then(|destination| destination.check_base(origin)),
                _ => Ok(()),
            },
            _ => Ok(()),
        };
        let verify: Result<Option<Oid>, Preparation> = (|| {
            if !already_laid {
                handed(packet, hash, "the claim's packet").map_err(Preparation::Verify)?;
                cloned.map_err(Preparation::Setup)?;
                // Main may have moved since this launch first sent its client base.
                if claimed.repeated
                    && let (CardKind::Work, Some(target)) = (file.card_kind, &file.target)
                    && matches!(target.base, Some(types::TargetBase::ClientBase(_)))
                {
                    file.tip = worktree::based(target).map_err(Preparation::Verify)?;
                }
            }
            if worker && file.card_kind == CardKind::Work && args.direct && !file.direct {
                return Err(Preparation::Verify(Error::WorktreeNeedsDirect));
            }
            let direct_base = if file.direct && file.card_kind == CardKind::Work {
                let target = direct_target(&file).map_err(Preparation::Verify)?;
                let fresh = if manual {
                    Some(direct_setup(dir, target)?)
                } else {
                    direct_grant(dir, &target.repository, &main).map_err(Preparation::Verify)?;
                    None
                };
                let base = if !already_laid
                    && target.base.is_some()
                    && (pending || matches!(mode, Take::ConfiguredWorker { .. }))
                {
                    Some(worktree::based(target).map_err(Preparation::Verify)?)
                } else {
                    None
                };
                // Fresh main is the submission floor and the checkout for unpinned work.
                if !already_laid && let Some(fresh) = fresh {
                    file.tip = fresh;
                }
                base
            } else {
                None
            };
            Ok(direct_base)
        })();
        let mut prepare = |direct_base| -> Result<(), Error> {
            if !already_laid {
                merge_tip =
                    worktree::check_out(dir, &file, pending, manual, direct_base, attempt_roots)?;
                worktree::lay_out(dir, &file, packet)?;
            }
            if pending {
                worktree::finished_checkout(dir)?;
            }
            Ok(())
        };
        let prepared = verify.and_then(|base| prepare(base).map_err(Preparation::Setup));
        if let Err(problem) = prepared {
            let reason =
                |error: &Error| format!("the worktree could not be set up for the claim: {error}");
            let (error, report) = match problem {
                Preparation::Verify(error) => {
                    let report = Report::release(types::Closing {
                        reason: reason(&error),
                        usage: None,
                    });
                    (error, report)
                }
                Preparation::Setup(error) => {
                    setup::publish(status, &Setup::failed(Stage::AfterClaim, &error));
                    let report = Report::setup_release(reason(&error), None);
                    (error, report)
                }
            };
            eprintln!(
                "cm: claim {} of launch {launch}: the worktree could not be set up, so it is given back: {error}",
                claimed.claim
            );
            let held = Held::Worktree {
                dir: dir.clone(),
                file: Box::new(file),
            };
            let delivery = if worker {
                Delivery::Worker(None)
            } else {
                Delivery::Hand
            };
            delivered(&held, Signer::Lane, report, delivery).await?;
            return Err(Halt::GivenBack {
                card: claimed.card.clone(),
                why: error,
            });
        }
        let setup = match file.card_kind {
            CardKind::Preflight | CardKind::Review | CardKind::Ship => Setup::Reading,
            _ => Setup::Ready,
        };
        setup::publish(status, &setup);
    }
    Ok(Taken {
        merge_tip,
        launch: launch.clone(),
        reply,
    })
}

enum Preparation {
    Verify(Error),
    Setup(Error),
}

/// The packet text cm holds for a claim must be the one the reply's `hash` names, the
/// SHA-256 of the text the claim was handed.
fn handed(text: &str, hash: &Option<String>, held: &str) -> Result<(), Error> {
    match hash {
        Some(hash) if !crate::git::sha256(text.as_bytes()).eq_ignore_ascii_case(hash) => {
            Err(Error::Input(format!(
                "{held} is not the packet the claim was handed, whose sha256 is {hash}"
            )))
        }
        Some(_) | None => Ok(()),
    }
}

pub async fn note(ctx: &Ctx, holder: &Holder, note: String) -> Result<(), Error> {
    let held = Held::new(ctx, holder)?;
    ctx.answer(&held.add_note(note).await?)
}

#[derive(clap::Args)]
pub struct SubmitArgs {
    #[command(flatten)]
    holder: Holder,
    /// What changed and how it was tested, for readers of the target repository. In a
    /// worktree it is the commit message of what the builder left uncommitted, and the
    /// pull request's body.
    #[arg(long)]
    summary: Option<String>,
    /// A template, rule or skill file the result makes the accepted one, as
    /// `<kind>/<id>=<path>` (a worktree of a repository that takes no pull requests).
    #[arg(long, requires = "worktree")]
    adopt: Vec<String>,
    /// Submit this commit, already on the target's main, instead of the worktree's work.
    /// In a worktree it is refused unless origin/main holds it after a fetch.
    #[arg(long)]
    commit: Option<String>,
    /// <input>/<cached input>/<output> tokens the harness reported for the claim.
    #[arg(long)]
    usage: Option<String>,
}

/// A file `--adopt` names: the revision of `kind`/`id` the result makes the accepted one.
struct Adopt {
    kind: RecipeKind,
    id: Id,
    path: String,
}

/// Parses every adoption before any commit: a recipe kind, an id and a nonempty path.
/// No name is given twice, with ids compared regardless of ASCII case as the API does.
fn adoptions(file: &ClaimFile, given: &[String]) -> Result<Vec<Adopt>, Error> {
    if !given.is_empty() && !file.direct {
        return Err(Error::Input(
            "--adopt needs a repository that takes no pull requests".to_owned(),
        ));
    }
    let mut adopts: Vec<Adopt> = Vec::new();
    for adopt in given {
        let bad = |why: &str| Error::Input(format!("--adopt {adopt}: {why}"));
        let (kind, id, path) = crate::lanes::recipe_file(adopt).map_err(|why| bad(&why))?;
        let same = |a: &Adopt| a.kind == kind && a.id == id;
        if adopts.iter().any(same) {
            return Err(bad("that name is adopted twice"));
        }
        adopts.push(Adopt {
            kind,
            id,
            path: path.to_owned(),
        });
    }
    Ok(adopts)
}

/// An adopted file's revision as the commit submitted holds it.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Adopted {
    kind: RecipeKind,
    id: Id,
    file: types::FileBody,
}

/// Each adopted file as `at`, a commit main holds, holds it, read before anything is sent.
fn read(dir: &Path, adopts: Vec<Adopt>, at: &Oid) -> Result<Vec<Adopted>, Error> {
    adopts
        .into_iter()
        .map(|adopt| {
            let file = crate::git::revision(dir, &adopt.path, at)?;
            Ok(Adopted {
                kind: adopt.kind,
                id: adopt.id,
                file,
            })
        })
        .collect()
}

/// The pin a report names for an adopted file: the API's reference for that revision and the
/// file's hash, both from the commit itself, so a report sent again is the same body.
fn pin(adopted: &Adopted) -> types::Pin {
    types::Pin {
        hash: adopted.file.hash.clone(),
        reference: format!(
            "cmrn::{}/{}@{}",
            adopted.kind, adopted.id, adopted.file.commit
        ),
    }
}

/// Why a submit stopped before its report: before anything could land, or once the direct
/// push of `head` may have landed, saying so with the one command that finishes.
enum Pushing {
    Stop(Error),
    /// The card was cancelled, so nothing is pushed or reported.
    Cancelled,
    Unsure {
        said: Error,
        head: Oid,
    },
}

impl From<Error> for Pushing {
    fn from(error: Error) -> Self {
        Self::Stop(error)
    }
}

/// What a submit's work comes to: the revision, each adopted file, and the commit a direct
/// push put on main.
type Worked = (types::RevisionBody, Vec<Adopted>, Option<Oid>);

/// A submission ready to send: its body, each adopted file, and the commit a direct push put
/// on main.
type Ready = (types::ResultBody, Vec<Adopted>, Option<Oid>);

/// What `cm work` knows of a push. A `cm submit` by hand knows none of it.
#[derive(Clone, Copy, Default)]
struct Bounds<'a> {
    /// Where a merge card's branch stood when its clone was made.
    merge_tip: Option<&'a Oid>,
    /// cm's own merge of a merge card, once it has made one.
    own: Option<merge::Own<'a>>,
    /// When the reads before the push are no longer tried again. With none they are made once.
    until: Option<u64>,
    /// The file the loop makes once the card is cancelled.
    cancellation: Option<&'a Path>,
}

impl Bounds<'_> {
    /// Stops a push for a card that was cancelled since its harness ended.
    fn uncancelled(&self) -> Result<(), Pushing> {
        match cancelled(self.cancellation)? {
            true => Err(Pushing::Cancelled),
            false => Ok(()),
        }
    }

    /// Makes a read the push waits on again while its command fails, as it does without a
    /// network, up to `until` or the card's cancellation. What the read answered is final, a
    /// refusal cm makes of it included.
    async fn reread<T>(&self, read: impl Fn() -> Result<T, Error>) -> Result<T, Pushing> {
        let mut wait = Duration::from_secs(1);
        loop {
            let answer = read();
            self.uncancelled()?;
            match answer {
                Err(error @ Error::Tool { .. })
                    if self
                        .until
                        .is_some_and(|end| crate::tokens::now() + wait.as_secs() < end) =>
                {
                    eprintln!("cm: {error}; trying again in {}s", wait.as_secs());
                    tokio::time::sleep(wait).await;
                    self.uncancelled()?;
                    wait = (wait * 2).min(Duration::from_secs(60));
                }
                answer => return Ok(answer?),
            }
        }
    }
}

/// Whether the loop has made the file that says the card was cancelled.
fn cancelled(marker: Option<&Path>) -> Result<bool, Error> {
    match marker {
        Some(path) => path.try_exists().map_err(|error| Error::io(path, error)),
        None => Ok(false),
    }
}

/// A branch ready for the same guarded push whether submitting or waiting.
struct Branch<'a> {
    dir: &'a Path,
    target: &'a types::Target,
    repo: worktree::Destination,
    head: Oid,
    tip: Oid,
    start: Option<&'a Oid>,
}

impl<'a> Branch<'a> {
    async fn prepare(
        dir: &'a Path,
        file: &ClaimFile,
        target: &'a types::Target,
        merge: Option<(&Oid, &'a Oid)>,
        summary: &str,
        bounds: Bounds<'a>,
    ) -> Result<Self, Pushing> {
        let name = target.branch.as_str();
        worktree::idle(dir, Some(name))?;
        crate::git::resets_push_urls(dir)?;
        let repo = worktree::forge_repo(dir)?;
        if merge.is_some() {
            repo.confirm_merge_on_origin(dir)?;
        }
        let mut head = match bounds.own {
            Some(merge::Own::Submits(own)) => own.clone(),
            Some(merge::Own::Behind(_)) | None => {
                worktree::commit_all(dir, summary)?;
                file.head(dir)?
            }
        };
        let tip = bounds.reread(|| crate::git::main_tip(dir)).await?;
        if let Some((accepted, _)) = merge
            && !worktree::merge_history(dir, accepted, &head, &tip)?
        {
            return Err(Error::Input(format!(
                "the first commit after {accepted} on the first-parent line to {head} must merge main, with the accepted head as its first parent"
            ))
            .into());
        }
        let mut start = merge.map(|(_, start)| start);
        if let Some(merge::Own::Behind(tried)) = bounds.own
            && bounds.reread(|| crate::git::remote_tip(dir, name)).await? == *tried
        {
            head = merge::joined(dir, &head, tried)?;
            start = Some(tried);
        }
        Ok(Self {
            dir,
            target,
            repo,
            head,
            tip,
            start,
        })
    }

    async fn push(&self, bounds: Bounds<'_>) -> Result<Option<u64>, Pushing> {
        let Self {
            dir,
            target,
            repo,
            head,
            tip,
            start,
        } = self;
        let name = target.branch.as_str();
        let listed = bounds
            .reread(|| match target.pull {
                Some(number) => worktree::adopted(dir, repo, number, name).map(Some),
                None => worktree::proposed(dir, repo, name, head),
            })
            .await?;
        if start.is_some() && listed.is_none() {
            return Err(
                Error::Input(format!("the merge branch {name} has no open pull request")).into(),
            );
        }
        worktree::unleaked(dir, tip, head)?;
        // `reread` has just looked for a cancellation, so the push needs no look of its own.
        worktree::push_to(dir, repo, name, head, *start)?;
        Ok(listed)
    }
}

async fn save_branch(held: &Held, bounds: Bounds<'_>) -> Result<(), Pushing> {
    let unsupported = || {
        Error::Input(
            "Only work on a card branch can wait. Ask for help with direct or merge work."
                .to_owned(),
        )
    };
    let Held::Worktree { dir, file } = held else {
        return Err(unsupported().into());
    };
    let Place::Branch(target) = file.place()? else {
        return Err(unsupported().into());
    };
    let branch = Branch::prepare(dir, file, target, None, "Save work in progress", bounds).await?;
    branch.push(bounds).await?;
    Ok(())
}

/// What a worktree's work card submits: in a repository that takes pull requests, its
/// pushed branch, the pull request and the change's patch id; otherwise its commit,
/// pushed to main, and each adopted file as that commit holds it. Every refusal cm can make
/// comes before the push. Once a direct push may have landed, a failure ends with the one
/// command that finishes; a plain submit never picks up from an earlier one. On a pull-request
/// card the reads of main and of the pull request are tried again ([`Bounds::reread`]).
async fn worked(
    dir: &Path,
    file: &ClaimFile,
    args: &SubmitArgs,
    adopts: Vec<Adopt>,
    bounds: Bounds<'_>,
) -> Result<Worked, Pushing> {
    let summary = args.summary.as_deref().ok_or(Error::Input(
        "a work card's submission needs --summary".to_owned(),
    ))?;
    let title = summary.lines().next().unwrap_or_default();
    if title.trim().is_empty() {
        return Err(Error::Input(
            "--summary needs a first line: it is the commit's and the pull request's title"
                .to_owned(),
        )
        .into());
    }
    public(summary)?;
    let place = file.place()?;
    let merge = match &place {
        Place::Merge(_, accepted) => {
            Some((accepted, bounds.merge_tip.ok_or(Error::MergeNeedsLoop)?))
        }
        _ => None,
    };
    match &place {
        Place::Branch(target) | Place::Merge(target, _) => {
            let branch = Branch::prepare(dir, file, target, merge, summary, bounds).await?;
            let head = &branch.head;
            let merge_base = crate::git::merge_base(dir, &branch.tip, head)?;
            let patch = worktree::patch_id(dir, &merge_base, head, merge.is_some())?;
            let listed = branch.push(bounds).await?;
            let pull = worktree::opened(
                dir,
                &branch.repo,
                &target.branch,
                head,
                listed,
                title,
                summary,
            )?;
            Ok((
                types::RevisionBody::PullBody(types::RevisionBodyPullBody {
                    head: head.to_string(),
                    kind: types::RevisionBodyPullBodyKind::Pull,
                    patch: patch.to_string(),
                    pull,
                }),
                Vec::new(),
                None,
            ))
        }
        Place::Detached { commit, .. } => {
            worktree::idle(dir, None)?;
            worktree::direct_destination(dir)?;
            worktree::commit_all(dir, summary)?;
            if crate::git::ancestor(dir, &file.head(dir)?, commit)? {
                return Err(Error::Input(
                    "the worktree has no commit beyond origin/main to submit".to_owned(),
                )
                .into());
            }
            let pushed = push_to_main(dir, file, &adopts, args, bounds)?;
            let files = read(dir, adopts, &pushed)
                .map_err(|e| Pushing::Stop(on_main(e, dir, file, &pushed, args)))?;
            Ok((commit_revision(pushed.to_string()), files, Some(pushed)))
        }
    }
}

/// Text `cm` puts on the public forge (a commit message, a pull request's title and body) never
/// holds a CMRN. Checked before anything is committed, so no commit `cm` makes holds one.
fn public(text: &str) -> Result<(), Error> {
    match text.to_ascii_lowercase().contains("cmrn:") {
        false => Ok(()),
        true => Err(Error::Input(
            "the summary holds a `cmrn:` reference, which never goes on the public forge: say what changed and how it was tested without it".to_owned(),
        )),
    }
}

/// A failure after a direct push put `pushed` on main that the same call sent again may meet
/// otherwise (no answer, a token or an upgrade refusal, a file that could not be read): it
/// ends with the one command that finishes the submit. A final refusal names none: the report
/// says what it leaves ([`left`]). It never says the claim has not reported: an earlier send
/// whose reply was lost may have landed, and the store refuses a closed epoch before it looks
/// for that send's receipt.
fn on_main(error: Error, dir: &Path, file: &ClaimFile, pushed: &Oid, args: &SubmitArgs) -> Error {
    Error::Input(format!(
        "{error}\n{pushed} is on main; this finishes the submit:\n{}",
        finishing(dir, file, pushed, args)
    ))
}

/// The one command that reports `commit`, on main, for this claim with what this submit
/// was given: the last line of a direct submit that stopped once its push may have landed.
fn finishing(dir: &Path, file: &ClaimFile, commit: &Oid, args: &SubmitArgs) -> String {
    let mut words = vec![
        "cm submit --worktree".to_owned(),
        shell_word(&dir.display().to_string()),
        format!("--launch {} --commit {commit}", file.launch),
    ];
    for adopt in &args.adopt {
        words.push(format!("--adopt {}", shell_word(adopt)));
    }
    if let Some(usage) = &args.usage {
        words.push(format!("--usage {}", shell_word(usage)));
    }
    words.join(" ")
}

pub(crate) fn shell_word(text: &str) -> String {
    if !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./=:@%+,".contains(&b))
    {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}

/// Puts the card's commits on main: rebased onto the tip a fetch read, then pushed without
/// force, again only while Git refuses the push as no fast-forward because main moved, three
/// tries. `HEAD` is never moved back. A push that fails any other way may have landed, so the
/// submit stops there, `HEAD` on the pushed commit, with the command that finishes.
fn push_to_main(
    dir: &Path,
    file: &ClaimFile,
    adopts: &[Adopt],
    args: &SubmitArgs,
    bounds: Bounds<'_>,
) -> Result<Oid, Pushing> {
    let mut before = Vec::new();
    for _ in 0..3 {
        let tip = crate::git::main_tip(dir)?;
        let previous = file.head(dir)?;
        if crate::git::ancestor(dir, &previous, &tip)? {
            return Err(Error::Input(format!(
                "main already holds {previous}; if it is the card's work, this finishes the submit:\n{}",
                finishing(dir, file, &previous, args)
            )).into());
        }
        let grant = direct_grant(dir, &direct_target(file)?.repository, &tip)?;
        git(
            dir,
            &[
                "rebase",
                "--quiet",
                "--reapply-cherry-picks",
                "--no-rebase-merges",
                "--no-update-refs",
                "--no-autostash",
                tip.as_str(),
            ],
        )
        .map_err(|error| {
            Error::Input(format!(
                "{error}\nthe rebase onto main's {tip} stopped: finish it with Git (`git rebase --continue` or `git rebase --abort`), then submit again"
            ))
        })?;
        let head = file.head(dir)?;
        if previous != head {
            before.push(previous);
        }
        if head == tip {
            return Err(Error::Input(format!(
                "nothing of the card's is left to push: main already holds every change. If main's {tip} holds the card's work, this finishes the submit:\n{}",
                finishing(dir, file, &tip, args)
            )).into());
        }
        if let Some(paths) = grant.by_hand(dir, &tip, &head)? {
            return Err(Error::Input(format!(
                "{}'s {DIRECT_GRANT} on main requires a merge by hand for {paths}. Ask the maintainer to merge the change.",
                grant.repository
            )).into());
        }
        for adopt in adopts {
            crate::git::revision(dir, &adopt.path, &head).map_err(|error| {
                Error::Input(format!(
                    "{error}: that is the card's work rebased onto main's {tip}, so main renamed or removed it since the claim; adopt it as main has it"
                ))
            })?;
        }
        worktree::unleaked(dir, &tip, &head)?;
        bounds.uncancelled()?;
        match crate::git::push_main(dir, &head) {
            Ok(crate::git::Pushed::Landed) => {
                if !before.is_empty() {
                    worktree::record_rebases(dir, before, tip, &head);
                }
                return Ok(head);
            }
            Ok(crate::git::Pushed::Moved) => {}
            Err(error) => {
                let said = Error::Input(format!(
                    "{error}\nthe push of {head} may have landed, and HEAD stays on it. If main holds it, this finishes the submit; if this says main does not, submit again as before:\n{}",
                    finishing(dir, file, &head, args)
                ));
                return Err(Pushing::Unsure { said, head });
            }
        }
    }
    Err(Pushing::Stop(Error::Input(
        "main moved on every push: submit again".to_owned(),
    )))
}

fn commit_revision(commit: String) -> types::RevisionBody {
    types::RevisionBody::CommitBody(types::RevisionBodyCommitBody {
        commit,
        kind: types::RevisionBodyCommitBodyKind::Commit,
    })
}

/// A named commit submits a work card's work: beyond main's tip when the claim was made, not
/// that tip itself or a commit main held before the claim.
fn beyond(dir: &Path, tip: &Oid, at: &Oid) -> Result<(), Error> {
    match at != tip && crate::git::ancestor(dir, tip, at)? {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "{at} is not beyond main's {tip} when the claim was made, so this claim cannot report it: what it holds is on main already. If that is the card's work, say so with `cm ask`"
        ))),
    }
}

/// Checks the claim's kind and parses adoptions before committing. Each adopted file is read
/// from the rebased commit before pushing and from the published commit before reporting.
async fn prepared(
    held: &Held,
    args: &SubmitArgs,
    usage: Option<types::Usage>,
    bounds: Bounds<'_>,
) -> Result<Ready, Pushing> {
    let (revision, files, pushed) = match (held, &args.commit) {
        (Held::Worktree { file, .. }, _) if file.card_kind != CardKind::Work => {
            return Err(Pushing::Stop(Error::Input(
                "this claim is not a work card's: post a verdict or a bug card's result".to_owned(),
            )));
        }
        (Held::Worktree { dir, file }, Some(commit)) => {
            let adopts = adoptions(file, &args.adopt)?;
            let at = crate::git::published(dir, commit)?;
            beyond(dir, &file.tip, &at)?;
            (
                commit_revision(at.to_string()),
                read(dir, adopts, &at)?,
                None,
            )
        }
        (Held::Worktree { dir, file }, None) => {
            let adopts = adoptions(file, &args.adopt)?;
            worked(dir, file, args, adopts, bounds).await?
        }
        (Held::Bare { .. }, Some(commit)) => (commit_revision(commit.clone()), Vec::new(), None),
        (Held::Bare { .. }, None) => {
            return Err(Pushing::Stop(Error::Input(
                "without --worktree, name the submission with --commit".to_owned(),
            )));
        }
    };
    let body = submission(revision, files.iter().map(pin).collect(), usage);
    Ok((body, files, pushed))
}

fn submission(
    revision: types::RevisionBody,
    adopts: Vec<types::Pin>,
    usage: Option<types::Usage>,
) -> types::ResultBody {
    types::ResultBody::Submission(types::ResultBodySubmission {
        adopts,
        kind: types::ResultBodySubmissionKind::Submission,
        revision,
        usage,
    })
}

/// Sends a prepared submission, keeping it according to who sends it. A failure after a
/// direct push, but for a final refusal or one kept unsent, says what finishes it.
async fn sent(
    held: &Held,
    (body, files, pushed): Ready,
    args: &SubmitArgs,
    delivery: Delivery<'_>,
) -> Result<types::Written, Error> {
    let report = Report::SubmitResult { body, files };
    match (
        delivered(held, Signer::Lane, report, delivery).await,
        held,
        pushed,
    ) {
        (Err(error), Held::Worktree { dir, file }, Some(pushed))
            if !matches!(error, Error::Unsent(_) | Error::Refused(_)) =>
        {
            Err(on_main(error, dir, file, &pushed, args))
        }
        (sent, _, _) => sent,
    }
}

pub async fn submit(ctx: &Ctx, args: SubmitArgs) -> Result<(), Error> {
    let usage = usage(&args.usage)?;
    let held = Held::new(ctx, &args.holder)?;
    if same(held.lane().as_str(), worktree::MERGE) {
        return Err(Error::MergeNeedsLoop);
    }
    match prepared(&held, &args, usage, Bounds::default()).await {
        Ok(ready) => ctx.answer(&sent(&held, ready, &args, Delivery::Hand).await?),
        Err(Pushing::Stop(error) | Pushing::Unsure { said: error, .. }) => Err(error),
        Err(Pushing::Cancelled) => Err(Error::Input(
            "the card was cancelled: nothing was pushed".to_owned(),
        )),
    }
}

#[derive(clap::Args)]
pub struct VerdictArgs {
    #[command(flatten)]
    holder: Holder,
    /// A conflict verdict is available for a ship claim.
    #[arg(
        value_enum,
        value_name = "VERDICT",
        required_unless_present = "verdict"
    )]
    word: Option<types::VerdictWord>,
    #[arg(long, value_enum, conflicts_with = "word")]
    verdict: Option<types::VerdictWord>,
    /// One finding, `<rubric row or new>=<text>`. Repeatable.
    #[arg(long)]
    finding: Vec<String>,
    /// For a ship gate: the merge commit the forge reports.
    #[arg(long)]
    merge_commit: Option<String>,
    /// Without --worktree, for a preflight: the commit of the target repository it read. In a
    /// worktree a preflight sends the commit the claim put it on.
    #[arg(long, conflicts_with = "worktree")]
    target: Option<String>,
    #[arg(long)]
    usage: Option<String>,
}

/// A gate's verdict holds only while the worktree is still on the commit it judged, which
/// it returns.
fn still_on(dir: &Path, file: &ClaimFile) -> Result<Oid, Error> {
    let (false, Place::Detached { commit, .. }) = (file.card_kind == CardKind::Work, file.place()?)
    else {
        return Err(Error::Input(
            "this claim is a work card's: submit it".to_owned(),
        ));
    };
    let head = crate::git::head(dir)?;
    match head == commit {
        true => Ok(commit),
        false => Err(Error::Input(format!(
            "HEAD moved to {head} from the judged {commit}"
        ))),
    }
}

/// A verdict to post: in a worktree, only while it is still on the judged commit, which a
/// preflight names as the commit it read.
pub(crate) fn judged(
    held: &Held,
    verdict: types::VerdictWord,
    findings: Vec<types::FindingBody>,
    merge_commit: Option<String>,
    target: Option<String>,
    usage: Option<types::Usage>,
) -> Result<types::ResultBody, Error> {
    if verdict == types::VerdictWord::Conflict
        && (!same(held.lane().as_str(), crate::run::SHIP)
            || matches!(held, Held::Worktree { file, .. } if file.card_kind != CardKind::Ship))
    {
        return Err(Error::Input(
            "only a ship claim can give a conflict verdict".to_owned(),
        ));
    }
    let target = match held {
        Held::Worktree { dir, file } => {
            let on = still_on(dir, file)?;
            (file.card_kind == CardKind::Preflight).then(|| on.to_string())
        }
        Held::Bare { .. } => target,
    };
    Ok(types::ResultBody::VerdictBody(
        types::ResultBodyVerdictBody {
            findings,
            kind: types::ResultBodyVerdictBodyKind::Verdict,
            merge_commit,
            target,
            usage,
            verdict,
        },
    ))
}

pub async fn verdict(ctx: &Ctx, args: VerdictArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    let verdict = args
        .word
        .or(args.verdict)
        .ok_or_else(|| Error::Input("name a verdict".to_owned()))?;
    let findings = args
        .finding
        .iter()
        .map(|f| {
            let (row, text) = f
                .split_once('=')
                .ok_or(Error::Input(format!("--finding {f}: <row>=<text>")))?;
            Ok(types::FindingBody {
                row: row.to_owned(),
                text: text.to_owned(),
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;
    let usage = usage(&args.usage)?;
    let body = judged(
        &held,
        verdict,
        findings,
        args.merge_commit,
        args.target,
        usage,
    )?;
    ctx.answer(&deliver(&held, Signer::Lane, Report::result(body)).await?)
}

#[derive(clap::Args)]
pub struct BugResultArgs {
    #[command(flatten)]
    holder: Holder,
    /// `resume` or `replace`; neither for a lane's bug card.
    #[arg(value_enum)]
    result: Option<Remedy>,
    /// Why, in one line. Required with resume or replace, and kept in the card's history.
    #[arg(long, requires = "result")]
    reason: Option<String>,
    /// For replace, optional and must match the newest front child's registered commit.
    /// Otherwise defaults to HEAD in a worktree, where origin/main must hold it.
    #[arg(long)]
    commit: Option<String>,
    #[arg(long)]
    usage: Option<String>,
}

/// A replace is reviewed in the card files' repository, even when the bug worker ran in
/// another one.
async fn replacement(
    epoch: &Id,
    bug: &str,
    supplied: Option<&str>,
    reason: Reason,
    usage: Option<types::Usage>,
) -> Result<types::ResultBody, Error> {
    let commit = crate::line::front_commit(epoch, bug).await?;
    if let Some(given) = supplied
        && given != commit.as_str()
    {
        return Err(Error::Input(format!(
            "--commit {given} differs from the newest front child's registered commit {commit}"
        )));
    }
    let word = types::RemedyWord::Replace;
    Ok(bug_report(
        Some(Decision { word, reason }),
        commit.into(),
        usage,
    ))
}

async fn remedied(
    held: &Held,
    decision: Option<Decision>,
    commit: Option<String>,
    usage: Option<types::Usage>,
) -> Result<(types::ResultBody, Option<String>), Error> {
    if let Some(Decision {
        word: types::RemedyWord::Replace,
        reason,
    }) = decision
    {
        let bug = held.claimed_bug().await?.ok_or_else(|| {
            Error::Input(format!(
                "no working bug card on {} holds claim {}",
                held.lane(),
                held.claim()
            ))
        })?;
        let body = replacement(held.epoch(), &bug, commit.as_deref(), reason, usage).await?;
        return Ok((body, Some(bug)));
    }
    let commit = match (held, commit) {
        (Held::Worktree { dir, .. }, commit) => {
            crate::git::published(dir, commit.as_deref().unwrap_or("HEAD"))?.to_string()
        }
        (Held::Bare { .. }, Some(commit)) => commit,
        (Held::Bare { .. }, None) => {
            return Err(Error::Input(
                "without --worktree, name the commit with --commit".to_owned(),
            ));
        }
    };
    Ok((bug_report(decision, commit, usage), None))
}

fn bug_report(
    decision: Option<Decision>,
    commit: String,
    usage: Option<types::Usage>,
) -> types::ResultBody {
    let (result, reason) = decision
        .map(|decision| (decision.word, decision.reason.into_text()))
        .unzip();
    types::ResultBody::BugResult(types::ResultBodyBugResult {
        adopts: Vec::new(),
        kind: types::ResultBodyBugResultKind::Result,
        reason,
        result,
        revision: commit_revision(commit),
        usage,
    })
}

/// A hand merge supplies both the reason to resume ship and the revision
/// for the bug result. Take and report under one launch, without a checkout.
pub(crate) async fn resume_merge(
    ctx: &Ctx,
    lane: &str,
    bug: &str,
    merge: Oid,
    reason: String,
    launch: Id,
) -> Result<(), Error> {
    let mut request = ClaimRequest {
        epoch: ctx.epoch()?,
        lane: &linked(lane, "get_demand")?,
        launch: &launch,
        card: Some(&linked(bug, "get_demand")?),
        plan: None,
        trace: telemetry::Claim::new(None),
        resume: None,
        status: None,
        marker: None,
    };
    let Some(types::ClaimReply::Claimed(claimed)) =
        request.send(Some(merge.to_string()), None).await?
    else {
        // Another worker may have claimed it since the pull request read.
        return Ok(());
    };
    let held = request.held(&claimed);
    // A named claim can return a descendant. Never resume one on this evidence.
    let report = if same(bug, &claimed.card) && claimed.card_kind == CardKind::Bug {
        let resume = Decision {
            word: types::RemedyWord::Resume,
            reason: Reason::given(Flag::Reason, Some(reason))?,
        };
        Report::result(bug_report(Some(resume), merge.to_string(), None))
    } else {
        Report::setup_release(
            format!("The merge answers only {bug}, not {}.", claimed.card),
            None,
        )
    };
    ctx.answer(&bare(&held, Signer::Lane, &report, Some(&claimed.card)).await?)
}

pub async fn bug_result(ctx: &Ctx, args: BugResultArgs) -> Result<(), Error> {
    let decision = match args.result {
        Some(word) => Some(Decision {
            word: word.into(),
            reason: Reason::given(Flag::Reason, args.reason)?,
        }),
        None => None,
    };
    let usage = usage(&args.usage)?;
    let held = Held::new(ctx, &args.holder)?;
    let (body, bug) = remedied(&held, decision, args.commit, usage).await?;
    let report = Report::result(body);
    let written = match &held {
        Held::Bare { .. } => bare(&held, Signer::Lane, &report, bug.as_deref()).await?,
        Held::Worktree { .. } => deliver(&held, Signer::Lane, report).await?,
    };
    ctx.answer(&written)
}

#[derive(clap::Args)]
pub struct CloseArgs {
    #[command(flatten)]
    holder: Holder,
    #[arg(long)]
    reason: String,
    #[arg(long)]
    usage: Option<String>,
}

#[derive(clap::Args)]
pub struct ReleaseArgs {
    #[command(flatten)]
    close: CloseArgs,
    /// Send it with the run token: the runner giving back a claim whose start it recorded.
    #[arg(long)]
    run: bool,
}

pub enum Closing {
    Ask(CloseArgs),
    Release(ReleaseArgs),
}

pub async fn close(ctx: &Ctx, closing: Closing) -> Result<(), Error> {
    let (args, signer) = match closing {
        Closing::Ask(args) => (args, None),
        Closing::Release(ReleaseArgs { close, run: false }) => (close, Some(Signer::Lane)),
        Closing::Release(ReleaseArgs { close, run: true }) => (close, Some(Signer::Run)),
    };
    let held = Held::new(ctx, &args.holder)?;
    let body = types::Closing {
        reason: args.reason,
        usage: usage(&args.usage)?,
    };
    let (signer, report) = match signer {
        None => (Signer::Lane, Report::Ask { body }),
        Some(signer) => (signer, Report::release(body)),
    };
    ctx.answer(&deliver(&held, signer, report).await?)
}

#[derive(clap::Args)]
pub struct LapseArgs {
    #[command(flatten)]
    holder: Holder,
    /// Send it with the run token: the runner cutting a claim whose start it recorded.
    #[arg(long)]
    run: bool,
}

/// A lapse ends no claim, so a worktree is left as it is. Sent again while the API gives no
/// answer: a second lapse of the same lease is repeated.
pub async fn lapse(ctx: &Ctx, args: LapseArgs) -> Result<(), Error> {
    let held = Held::new(ctx, &args.holder)?;
    let signer = match args.run {
        true => Signer::Run,
        false => Signer::Lane,
    };
    let (epoch, claim) = (held.epoch().to_string(), held.claim().to_owned());
    let written = api::patiently(|| {
        let (client, epoch, claim) = (held.client(signer)?, epoch.clone(), claim.clone());
        Ok(async move { call!(client, lapse, &epoch, &claim) })
    })
    .await?;
    ctx.answer(&written)
}

#[derive(clap::Args)]
pub struct ChildArgs {
    #[command(flatten)]
    holder: Holder,
    /// The child's id; the file's name without its extension by default.
    #[arg(long)]
    card: Option<Id>,
    /// The child's lane.
    #[arg(long)]
    on: Id,
    /// The child's card file. Without `--at`, `<cards folder>/<epoch>/<id>.md` in any checkout.
    #[arg(long)]
    file: PathBuf,
    /// A commit origin's main holds the file at. Without it, cm puts the file on main itself.
    #[arg(long)]
    at: Option<String>,
    /// Put the child in front of the bug card's subject: the subject waits for it.
    #[arg(long)]
    front: bool,
    #[command(flatten)]
    said: crate::line::Said,
}

pub async fn child(ctx: &Ctx, args: ChildArgs) -> Result<(), Error> {
    use crate::plan::CardFile;
    let held = Held::new(ctx, &args.holder)?;
    let card = crate::stem(&args.file, args.card)?;
    // First, since the line check can push a stop card.
    let source = match args.at {
        Some(at) => {
            let file = crate::git::registered(&args.file, &at)?;
            if let Some(why) = crate::plan::misjudged(&file.text) {
                return Err(Error::Input(format!(
                    "{}: {why}: nothing was pushed or registered",
                    file.path
                )));
            }
            CardFile::Registered(file)
        }
        None => CardFile::Draft(child_draft(&args.file, &card, held.epoch())?),
    };
    let follows = args.said.child(&args.on, source.content().1)?;
    if let Some(follows) = &follows {
        crate::line::check(
            held.epoch(),
            follows,
            &args.file,
            crate::line::Source::Child,
        )
        .await?;
    }
    // The client next: without the lane's token, nothing is pushed.
    let client = held.client(Signer::Lane)?;
    let (file, published) = match source {
        CardFile::Registered(file) => (file, None),
        CardFile::Draft(draft) => {
            let file = crate::git::publish_child(&draft)?;
            let published = (file.path.clone(), file.commit.clone());
            (file, Some(published))
        }
    };
    let body = types::ChildBody {
        file,
        follows: follows.map(Id::into),
        front: args.front,
        lane: args.on.to_string(),
    };
    let created = call!(
        client,
        create_child,
        held.epoch().as_str(),
        held.claim(),
        card.as_str(),
        &body
    );
    match (created, published) {
        (Ok(created), _) => ctx.answer(&created),
        (Err(why), Some((path, commit))) => Err(Error::ChildUnregistered {
            path,
            commit,
            why: Box::new(why),
        }),
        (Err(why), None) => Err(why),
    }
}

/// The child's file, read once, and refused with every reason it is not `card`'s: its path,
/// its folder on origin's main, its header and its Importance. Once pushed it could not be
/// corrected.
fn child_draft(file: &Path, card: &Id, epoch: &Id) -> Result<crate::git::Draft, Error> {
    let draft = crate::git::Draft::read(file)?;
    let path = draft.path();
    let own = format!("{epoch}/{card}.md");
    let mut whys = Vec::new();
    if path != own && !path.ends_with(&format!("/{own}")) {
        whys.push(format!("this card's file is <cards folder>/{own}"));
    } else if !draft.folder_on_main()? {
        whys.push(format!(
            "origin's main holds no such folder: a card goes in the {epoch}/ folder main already has"
        ));
    }
    whys.extend(crate::plan::unfit(
        draft.text(),
        &format!("cmrn:{epoch}:card/{card}"),
    ));
    whys.extend(crate::plan::misjudged(draft.text()));
    match whys.is_empty() {
        true => Ok(draft),
        false => Err(Error::Input(format!(
            "{path}: {}: nothing was pushed or registered. Correct the file and run this again",
            whys.join("; ")
        ))),
    }
}

#[derive(clap::Args)]
#[command(override_usage = "cm work [OPTIONS] --lane <LANE> [-- <COMMAND>...]
       cm work --resend --worktree <WORKTREE>")]
pub struct WorkArgs {
    #[arg(long, help = format!(
        "The card's worktree holds the newest claim in `.cm/claim.json`. Defaults to \
         trees.noindex/<lane>/<launch> beside the runner settings file. {REUSE}\n\
         Example: cm --epoch demo work --lane build --card A --worktree ./checkout"
    ))]
    worktree: Option<PathBuf>,
    /// Send the report kept in `.cm/unsent.json` without starting an agent. A receipt
    /// or a final refusal removes the file. With no answer it stays.
    /// From the worktree, run `cm work --resend --worktree .`.
    #[arg(long, requires = "worktree", conflicts_with = "worker")]
    resend: bool,
    #[command(flatten)]
    dry: dry::DryArgs,
    #[command(flatten)]
    worker: Option<Worker>,
}

#[derive(clap::Args)]
#[group(id = "worker")]
pub struct Worker {
    /// The lane the card is claimed on.
    #[arg(long)]
    lane: Id,
    /// A recorded launch. Omit to record a new start.
    #[arg(long)]
    launch: Option<Id>,
    /// Take this card or a gate, bug or child card under it, in or out of turn.
    /// Omit to take the lane's head. On a lane of several engines cm reads this card first and
    /// starts the engine whose model it names, or the lane's first. Without --card it starts
    /// the first, and gives back a head card that names another.
    #[arg(long)]
    card: Option<Id>,
    /// Lane table for manual work. Defaults to the user's cm config or lanes.toml beside it.
    #[arg(long)]
    lanes: Option<PathBuf>,
    /// Runner settings for manual work. Defaults to the user's cm config or settings.toml beside it.
    /// Model starts list accounts with read and ask for admission with the lane token.
    /// A supplied Claude command keeps the login named by CLAUDE_CONFIG_DIR.
    #[arg(long)]
    settings: Option<PathBuf>,
    #[arg(long, hide = true, value_parser = |s: &str| serde_json::from_str::<Box<crate::spend::Kit>>(s))]
    runner_kit: Option<Box<crate::spend::Kit>>,
    /// The runner's kit is one of the lane's `also` engines, not its first.
    #[arg(long, hide = true, requires = "runner_kit")]
    also_engine: bool,
    /// The lane table `{permissions}` in the runner's command goes by.
    #[arg(long, hide = true, requires = "runner_kit")]
    permissions: Option<PathBuf>,
    /// The runner's best-effort note for the named work card.
    #[arg(long, hide = true)]
    start_note: Option<String>,
    /// For a work card, work detached and commit straight to main. Requires a matching
    /// .cm-direct.toml on origin/main.
    #[arg(long)]
    direct: bool,
    /// Where the loop leaves its independent clones.
    #[arg(long = "attempts-in", hide = true)]
    attempt_roots: Vec<PathBuf>,
    #[arg(long, hide = true, value_parser = CloneOrigins::parse)]
    clone_origins: Option<Box<CloneOrigins>>,
    /// Earlier agents on this lane that may still be claiming the head.
    #[arg(long, hide = true)]
    after_start: Vec<PathBuf>,
    /// The runner's per-launch setup outcome file.
    #[arg(long, hide = true)]
    setup_status: Option<PathBuf>,
    #[arg(long, hide = true, value_parser = |s: &str| serde_json::from_str::<Box<run::Watch>>(s))]
    refusal: Option<Box<run::Watch>>,
    /// With --launch, overrides the configured harness. Reads the packet on stdin and
    /// leaves its result in `.cm/result.json` following `.cm/result.schema.json`.
    #[arg(last = true)]
    command: Vec<String>,
}

struct WorkerConfig {
    lanes: PathBuf,
    settings: Option<PathBuf>,
}

impl WorkerConfig {
    fn retry(&self, ctx: &Ctx, worker: &Worker, launch: &Id, dir: &Path) -> Result<String, Error> {
        let mut command = vec![
            "cm".to_owned(),
            "--epoch".to_owned(),
            shell_word(ctx.epoch()?.as_str()),
            "work".to_owned(),
            "--lane".to_owned(),
            shell_word(worker.lane.as_str()),
            "--launch".to_owned(),
            shell_word(launch.as_str()),
            "--worktree".to_owned(),
            shell_word(&dir.to_string_lossy()),
            "--lanes".to_owned(),
            shell_word(&self.lanes.to_string_lossy()),
        ];
        if ctx.json {
            command.push("--json".to_owned());
        }
        if let Some(settings) = &self.settings {
            command.extend([
                "--settings".to_owned(),
                shell_word(&settings.to_string_lossy()),
            ]);
        }
        if let Some(card) = &worker.card {
            command.extend(["--card".to_owned(), shell_word(card.as_str())]);
        }
        if worker.direct {
            command.push("--direct".to_owned());
        }
        Ok(command.join(" "))
    }
}

async fn plan(
    ctx: &Ctx,
    worker: &Worker,
    launch: &Id,
    checkout: Checkout,
    loop_worker: bool,
) -> Result<(WorkerPlan, Option<WorkerConfig>), Error> {
    // The loop already resolved its lane and authorized its start. Its child uses that
    // configuration even if the user's default lane table differs or cannot be read.
    if let Checkout::Existing(dir) | Checkout::Missing(dir) = &checkout
        && loop_worker
        && let Some(kit) = worker.runner_kit.as_deref()
        && !worker.command.is_empty()
    {
        let command = Line::handed(
            &kit.harness,
            worker.command.clone(),
            worker.permissions.as_deref(),
        )?;
        let mut plan = WorkerPlan::explicit(dir.clone(), command);
        plan.kit = Some(kit.clone());
        plan.also = worker.also_engine;
        return Ok((plan, None));
    }
    let needs_settings = worker.command.is_empty() || checkout.needs_origin()?;
    let table = ctx.lane_table(worker.lanes.as_deref());
    if let Checkout::Existing(dir) = &checkout
        && !needs_settings
        && worker.lanes.is_none()
        && (matches!(table, Err(Error::MissingConfigDirectory))
            || matches!(&table, Err(Error::Io { why, .. }) if why.kind() == std::io::ErrorKind::NotFound))
    {
        let mut plan = WorkerPlan::explicit(dir.clone(), Line::given(worker.command.clone()));
        plan.meter_supplied_command(worker.settings.as_deref())?;
        // A supplied model command can name its own login without a lane table.
        if worker.settings.is_none() || plan.configured_account().is_some() {
            return Ok((plan, None));
        }
    }
    let (lanes, table) = table?;
    let settings = if needs_settings {
        Some(
            worker
                .settings
                .clone()
                .map_or_else(|| ctx.config()?.settings(), Ok)?,
        )
    } else {
        None
    };
    let engines = table
        .row(worker.lane.as_str())
        .map_or_else(Vec::new, types::LaneRow::engines);
    let engine = match &worker.card {
        Some(card) if worker.command.is_empty() && engines.len() > 1 => {
            let view = crate::plan::view(ctx.epoch()?, card).await?;
            let models = engines.iter().map(|engine| engine.model.as_str());
            crate::lanes::engine_of(models, worker.lane.as_str(), &view)
        }
        _ => 0,
    };
    let mut plan = run::manual(
        (&worker.lane, engine),
        launch,
        (&lanes, &table),
        settings.as_deref(),
        checkout,
        worker.command.clone(),
    )?;
    if !worker.command.is_empty() {
        plan.meter_supplied_command(worker.settings.as_deref())?;
    }
    Ok((plan, Some(WorkerConfig { lanes, settings })))
}

/// What a card's worker reported, once the API has it.
enum Said {
    Submission,
    Verdict(types::VerdictWord),
    BugResult(Option<types::RemedyWord>),
    Ask,
    Wait,
    /// The claim was given back, for this reason.
    GivenBack(String),
    /// Nothing: the loop cancelled the card.
    Cancelled,
}

/// One launch's work, start to finish.
enum Turn {
    Unclaimed(Box<Taken>),
    Worked { card: String, said: Said },
}

/// An error that ends a launch's work.
enum Halt {
    /// It stopped the work on `card`, whose claim is given back.
    GivenBack { card: String, why: Error },
    /// Nothing was claimed, or the claim may still be open.
    Error(Error),
}

impl From<Error> for Halt {
    fn from(error: Error) -> Self {
        Self::Error(error)
    }
}

impl From<Halt> for Error {
    fn from(halt: Halt) -> Self {
        match halt {
            Halt::GivenBack { why, .. } | Halt::Error(why) => why,
        }
    }
}

pub async fn work(ctx: &Ctx, args: WorkArgs) -> Result<(), Error> {
    if args.resend {
        let dir = args
            .worktree
            .ok_or_else(|| Error::Input("--resend needs --worktree".to_owned()))?;
        return resend(ctx, &dir).await;
    }
    let mut worker = args.worker.ok_or_else(|| {
        Error::Input("give --lane to work a card, or --resend with --worktree".to_owned())
    })?;
    if let Some(limits) = args.dry.limits() {
        return dry::run(ctx, &worker, limits).await;
    }
    let launch = Launch::resolve(worker.launch.take())?;
    match one(
        ctx,
        Out::Stdout,
        &worker,
        &launch,
        args.worktree,
        &mut RefCell::default(),
    )
    .await?
    {
        Turn::Unclaimed(taken) => taken.show(ctx, Out::Stdout, &worker.lane, worker.card.as_ref()),
        Turn::Worked { .. } => Ok(()),
    }
}

/// One launch: a claim, the worker's command, and its report. What it prints of the claim and
/// the report, and what the command prints, go to `out`.
async fn one(
    ctx: &Ctx,
    out: Out,
    worker: &Worker,
    launch: &Launch,
    worktree: Option<PathBuf>,
    history: &mut RefCell<run::Logins>,
) -> Result<Turn, Halt> {
    // A manual retry can inherit the launch variable. Only the loop passes its
    // resolved kit and setup record alongside the named card and checkout.
    let loop_worker = worker.runner_kit.is_some()
        && worker.setup_status.is_some()
        && worker.card.is_some()
        && worktree.is_some()
        && matches!(launch, Launch::Recorded(launch) if std::env::var_os(run::RUN_WORKER_LAUNCH)
            .is_some_and(|id| id == launch.as_str()));
    let merging = same(worker.lane.as_str(), worktree::MERGE);
    if merging && (!loop_worker || worker.clone_origins.is_none() || worker.direct) {
        return Err(Error::MergeNeedsLoop.into());
    }
    if matches!(launch, Launch::New(_)) && !worker.command.is_empty() {
        return Err(Error::WorkerCommandNeedsLaunch.into());
    }
    ctx.epoch()?;
    let checkout = Checkout::find(worktree)?;
    if merging && !matches!(checkout, Checkout::Missing(_)) {
        return Err(Error::Input("merge work needs a new clone".to_owned()).into());
    }
    let (plan, config) = plan(ctx, worker, launch.id(), checkout, loop_worker).await?;
    // Before the start is recorded: at the push, the build would already be spent. The loop
    // looked for its own workers. The clone may not exist yet.
    if !loop_worker {
        crate::git::resets_push_urls(Path::new("."))?;
    }
    let dir = &plan.dir;
    let retry = if let (Launch::New(id), Some(config)) = (launch, &config) {
        config.retry(ctx, worker, id, dir)?
    } else {
        String::new()
    };
    let mode = match (config, loop_worker) {
        (Some(_), _) => Take::ConfiguredWorker {
            plan: &plan,
            retry: &retry,
            history,
        },
        (None, true) => Take::LoopWorker(&plan),
        (None, false) => Take::ExplicitWorker(&plan),
    };
    let claim = ClaimArgs {
        lane: worker.lane.clone(),
        launch: None,
        card: worker.card.clone(),
        base: None,
        worktree: Some(dir.clone()),
        direct: worker.direct || plan.adopts,
    };
    if loop_worker {
        run::wait_for_claims(&worker.after_start).await?;
    }
    let taken = take(
        ctx,
        &claim,
        launch,
        mode,
        worker.clone_origins.as_deref(),
        worker.setup_status.as_deref(),
        &worker.attempt_roots,
    )
    .await?;
    if !matches!(taken.reply, Some(types::ClaimReply::Claimed(_))) {
        return Ok(Turn::Unclaimed(Box::new(taken)));
    }
    taken.show(ctx, out, &claim.lane, claim.card.as_ref())?;
    let Taken { merge_tip, .. } = taken;
    let file = ClaimFile::held(dir, launch.id())?;
    let lease_until = file.lease_until;
    let generation = file.generation;
    let pins = file.pins.clone();
    let kind = file.card_kind;
    let agent = match kind {
        CardKind::Preflight | CardKind::Review => "reader",
        CardKind::Ship | CardKind::Check => "script",
        CardKind::Work | CardKind::Bug => crate::lanes::work_agent(file.lane.as_str()),
    };
    let card = file.card.clone();
    let note = worker
        .start_note
        .clone()
        .zip(claim.card)
        .filter(|(_, card)| {
            merge_tip.is_none() && kind == CardKind::Work && same(&file.card, card.as_str())
        });
    // Built once, so a retry after a refusal reads the same text.
    let mut change = change(dir, &file, agent);
    let held = Held::Worktree {
        dir: dir.clone(),
        file: Box::new(file),
    };
    // One send with the lane token. A warning note cannot stop the harness.
    if let Some((note, card)) = note
        && let Err(error) = held.add_note(note).await
    {
        eprintln!("cm work: {card}: could not leave review note: {error}");
    }
    // A configured manual launch resolves the same harness locally that
    // the loop identifies for its child through the environment.
    let account = plan.configured_account().or_else(telemetry::account);
    let launch = held.launch(account.as_deref());
    let cancellation = worker.setup_status.as_deref().map(setup::cancellation);
    let mut bounds = Bounds {
        merge_tip: merge_tip.as_ref(),
        own: None,
        // The harness is cut at the same time, so what is left is for the report.
        until: lease_until.map(|end| end.saturating_sub(harness::LEFT)),
        cancellation: cancellation.as_deref(),
    };
    let left_alone =
        || eprintln!("cm work: card cancelled, leaving the worktree without reporting");
    let delivery = Delivery::Worker(worker.setup_status.as_deref());
    let tried;
    if merging {
        match merge::tried(&held, bounds, worker.setup_status.as_deref()).await {
            Ok(merge::Tried::Submits(ready, args, line)) => {
                let written = sent(&held, *ready, &args, delivery).await?;
                if let Held::Worktree { file, .. } = &held {
                    merge::logged(&file.card, worker.setup_status.as_deref(), &line);
                }
                ctx.answer_on(out, &written)?;
                return Ok(Turn::Worked {
                    card,
                    said: Said::Submission,
                });
            }
            Ok(merge::Tried::Agent(agent)) => {
                change = agent.told;
                tried = agent.merge;
                bounds.own = tried.as_ref().map(merge::Own::Behind);
            }
            Ok(merge::Tried::Cancelled) => {
                left_alone();
                return Ok(Turn::Worked {
                    card,
                    said: Said::Cancelled,
                });
            }
            Err(stop) => return stopped((&held, &card), stop, Stop::Work(None)).await,
        }
    }
    enum OnRefusal {
        Retry,
        Ask(Option<Id>),
    }
    let mut on_refusal = OnRefusal::Retry;
    let mut switch = plan.switch();
    loop {
        let trace = Span::new("cm.worker", launch);
        if let Some(kit) = &plan.kit {
            trace.text("cm.harness", &kit.harness);
            trace.text("gen_ai.request.model", &kit.model);
            trace.text("cm.effort", &kit.effort);
        }
        let cancelled = || {
            cancelled(bounds.cancellation).inspect_err(|_| trace.failed(Failure::CancellationCheck))
        };
        let traced_left_alone = || {
            trace.outcome("cancelled");
            left_alone();
        };
        if cancelled()? {
            trace.outcome("cancelled");
            return Ok(Turn::Worked {
                card,
                said: Said::Cancelled,
            });
        }
        let ran = harness::ran(
            dir,
            &plan.command,
            plan.profile_dir(),
            &trace,
            launch,
            harness::Ends::WithResult {
                switch: switch.take(),
                cancel: cancellation.as_deref(),
                lease_until,
                generation,
                pins: &pins,
                kit: plan.kit.as_ref(),
                retry_of: match &on_refusal {
                    OnRefusal::Retry => None,
                    OnRefusal::Ask(previous) => previous.as_ref(),
                },
                added: change.as_deref(),
                out,
            },
            || Ok(()),
        );
        let ran = match ran {
            Ok(mut run) => {
                plan.started(history.get_mut());
                if loop_worker && let Some(watch) = &worker.refusal {
                    watch.commands(run.refused, launch, run.attempt_id.as_ref());
                }
                let usage = run.meter.as_ref().and_then(crate::spend::Meter::api);
                // The final event can refuse the account even after a valid result was written.
                // Save that before the run is sent: the loop must not start another worker on
                // the account while the API is slow to answer.
                let refusal = if let Some(account) = account.as_deref()
                    && let Some(refusal) = run.account_refusal(account)
                {
                    if loop_worker && let Some(watch) = &worker.refusal {
                        watch.refused(&refusal, run.used_tokens);
                    } else {
                        history.get_mut().worker_refused(account, &refusal);
                    }
                    (!run.used_tokens).then_some(refusal)
                } else {
                    None
                };
                let hash = run.packet_hash.clone();
                if let Held::Worktree { file, .. } = &held {
                    let recorded = async {
                        let whose = crate::spend::Whose::claimed(file, hash.as_deref())?;
                        let kit = plan.kit.clone();
                        crate::spend::record(whose, kit, &plan.command.args, &mut run, &trace).await
                    };
                    if let Err(error) = recorded.await {
                        eprintln!("cm work: could not record spend: {error}");
                    }
                }
                Ok((run, usage, refusal))
            }
            Err(error) => Err(error),
        };
        // A cancellation during lease grace or output draining also rules
        // out a retry or report, including a release after a command failure.
        let cancelled = cancelled()?;
        // Only a missing or invalid result needs the refusal as a release reason in report_worker.
        let (mut run, usage, refusal) = match ran {
            Ok(ran) => ran,
            Err(error) if cancelled => {
                trace.outcome("cancelled");
                return Err(error.into());
            }
            Err(error) => {
                trace.failed(Failure::Harness);
                let stop = Error::Input(format!("the {agent}'s command did not run: {error}"));
                return trace
                    .in_scope(stopped((&held, &card), stop, Stop::Work(None)))
                    .await;
            }
        };
        if cancelled {
            run.status = Ran::Cancelled;
        }
        let ended = match run.status {
            Ran::Cancelled => {
                traced_left_alone();
                return Ok(Turn::Worked {
                    card,
                    said: Said::Cancelled,
                });
            }
            Ran::Exited(status) if !status.success() => {
                format!("the {agent}'s command failed: {status}")
            }
            Ran::Cut { .. } => {
                format!(
                    "the claim's lease had ten minutes left, so cm killed the {agent}'s command"
                )
            }
            Ran::Exited(status) => format!("the {agent}'s command ended with {status}"),
        };
        let mut outcome = harness::said(dir, kind, agent, &run);
        let ending = if let Outcome::Missing(problem) | Outcome::Invalid(problem) = &outcome
            && let Some(kit) = &plan.kit
            && kit.harness == "codex-exec"
            && let Some(line) = run.codex_refusal()
        {
            if let OnRefusal::Retry = on_refusal {
                eprintln!(
                    "cm work: provider refused and {problem}, retrying once in the same clone"
                );
                trace.failed(Failure::ProviderRefused);
                on_refusal = OnRefusal::Ask(run.attempt_id);
                continue;
            }
            outcome = refusal_ask(dir, kit, line);
            Err(Failure::ProviderRefused)
        } else {
            match &outcome {
                _ if matches!(run.status, Ran::Cut { .. }) => Err(Failure::LeaseCutoff),
                _ if matches!(run.status, Ran::Exited(status) if !status.success()) => {
                    Err(Failure::WorkerFailed)
                }
                Outcome::Missing(_) => Err(Failure::MissingResult),
                Outcome::Invalid(_) => Err(Failure::InvalidResult),
                Outcome::Blocked(_) => Err(Failure::Blocked),
                Outcome::Ask(_) => Ok("ask"),
                Outcome::Wait { .. } => Ok("wait"),
                Outcome::Submit { .. } => Ok("submit"),
                Outcome::Verdict { .. } => Ok("verdict"),
                Outcome::Result(_) => Ok("bug_result"),
            }
        };
        if matches!(refusal, Some(harness::Refusal::SignedOut))
            && matches!(outcome, Outcome::Missing(_) | Outcome::Invalid(_))
        {
            setup::publish(worker.setup_status.as_deref(), &Setup::SignedOut);
        } else if matches!(
            kind,
            CardKind::Preflight | CardKind::Review | CardKind::Ship
        ) {
            let setup = match &outcome {
                Outcome::Blocked(reason) => Setup::Blocked {
                    reason: reason.clone(),
                },
                _ => Setup::Ready,
            };
            setup::publish(worker.setup_status.as_deref(), &setup);
        }
        let refusal = refusal
            .zip(account.as_deref())
            .map(|(refusal, account)| match refusal {
                harness::Refusal::Usage(message) => format!("{account}: {message}"),
                harness::Refusal::SignedOut => format!("{account}: signed out"),
            });
        let result = trace
            .in_scope(report_worker(
                (&held, &card, delivery),
                run.status,
                usage,
                outcome,
                refusal,
                ended,
                bounds,
            ))
            .await;
        let (written, said) = match result {
            Ok(Some(reported)) => reported,
            Ok(None) => {
                traced_left_alone();
                return Ok(Turn::Worked {
                    card,
                    said: Said::Cancelled,
                });
            }
            Err((failure, error)) => {
                trace.failed(ending.err().unwrap_or(failure));
                return Err(error);
            }
        };
        match ending {
            Err(category) => trace.failed(category),
            Ok(_) if matches!(said, Said::Ask) => trace.outcome("ask"),
            Ok(kind) => trace.outcome(kind),
        }
        ctx.answer_on(out, &written)?;
        return Ok(Turn::Worked { card, said });
    }
}

/// The change against main's tip as fetched for the claim. A failure to build
/// this addition never stops the harness from reading the packet.
fn change(dir: &Path, file: &ClaimFile, agent: &str) -> Option<String> {
    let text = match (file.card_kind, &file.judges) {
        (CardKind::Review, Some(types::RevisionBody::PullBody(pull))) => {
            worktree::replied(&pull.head, "judged commit")
                .and_then(|head| trunk::build(dir, &file.tip, &head, None, trunk::CAP))
                .map(Some)
        }
        (CardKind::Work, _) if file.generation > 1 => file.place().and_then(|place| {
            let Place::Branch(target) = place else {
                return Ok(None);
            };
            worktree::pull_head(dir, target)?
                .map(|head| trunk::for_builder(dir, &file.tip, &head))
                .transpose()
        }),
        _ => return None,
    };
    match text {
        // A packet need not end with a line break.
        Ok(text) => text.map(|text| format!("\n\n{text}")),
        Err(error) => {
            eprintln!(
                "cm work: {}: the {agent} gets the packet without the change's diff and files: {}",
                file.card,
                one_line(&error.to_string())
            );
            None
        }
    }
}

fn refusal_ask(dir: &Path, kit: &crate::spend::Kit, line: &str) -> Outcome {
    let clone = std::path::absolute(dir).unwrap_or_else(|error| {
        eprintln!("cm work: resolving the clone path: {error}");
        dir.to_owned()
    });
    Outcome::Ask(format!(
        "The provider refused twice (harness {}, model {}). Work remains in {}.\n\
         Only the owner may release, change or drop the card.\n{line}",
        kit.harness,
        kit.model,
        clone.display(),
    ))
}

// A preparation error can lead to a successful release. Keep the worker's
// failure separate from the outcome of sending that release. There is no receipt when the card
// was cancelled before its push: nothing is reported.
type WorkerReport = Result<Option<(types::Written, Said)>, (Failure, Halt)>;

async fn report_worker(
    (held, card, delivery): (&Held, &str, Delivery<'_>),
    ran: Ran,
    usage: Option<types::Usage>,
    outcome: Outcome,
    refusal: Option<String>,
    ended: String,
    bounds: Bounds<'_>,
) -> WorkerReport {
    let closing = |reason: String| types::Closing {
        reason,
        usage: usage.clone(),
    };
    let report = match outcome {
        Outcome::Missing(problem) | Outcome::Invalid(problem) => {
            if let Some(reason) = refusal {
                Ok((
                    Report::setup_release(reason.clone(), usage.clone()),
                    Said::GivenBack(reason),
                ))
            } else {
                let mut reason = format!("{ended}, and {problem}");
                if let Ran::Cut { cutoff, program } = ran {
                    reason.push_str(&format!(
                        ". Command {program:?} (cutoff at Unix timestamp {cutoff})"
                    ));
                }
                Ok((
                    Report::release(closing(reason.clone())),
                    Said::GivenBack(reason),
                ))
            }
        }
        Outcome::Ask(ask) => Ok((Report::Ask { body: closing(ask) }, Said::Ask)),
        Outcome::Wait { until, note } => match save_branch(held, bounds).await {
            Ok(()) => Ok((Report::wait(until.into(), note, usage.clone()), Said::Wait)),
            Err(Pushing::Cancelled) => return Ok(None),
            Err(Pushing::Stop(stop) | Pushing::Unsure { said: stop, .. }) => Err(stop),
        },
        Outcome::Submit { summary, adopt } => {
            return submitted((held, card, delivery), summary, adopt, usage, bounds).await;
        }
        Outcome::Blocked(why) => {
            let reason = format!("the reader could not check the subject: {why}");
            Ok((
                Report::setup_release(reason.clone(), usage.clone()),
                Said::GivenBack(reason),
            ))
        }
        Outcome::Verdict { verdict, findings } => {
            judged(held, verdict, findings, None, None, usage.clone())
                .map(|body| (Report::result(body), Said::Verdict(verdict)))
        }
        Outcome::Result(decision) => {
            let word = decision.as_ref().map(|decision| decision.word);
            remedied(held, decision, None, usage.clone())
                .await
                .map(|(body, _)| (Report::result(body), Said::BugResult(word)))
        }
    };
    match report {
        Ok((report, said)) => match delivered(held, Signer::Lane, report, delivery).await {
            Ok(written) if matches!(written.receipt, types::Receipt::Asked(_)) => {
                Ok(Some((written, Said::Ask)))
            }
            Ok(written) => Ok(Some((written, said))),
            Err(stop @ Error::Landing(_)) => stopped((held, card), stop, Stop::Work(usage))
                .await
                .map_err(|error| (Failure::Report, error)),
            Err(error) => Err((Failure::Report, error.into())),
        },
        Err(stop) => stopped((held, card), stop, Stop::Work(usage))
            .await
            .map_err(|error| (Failure::Preparation, error)),
    }
}

/// Step 7 for a work card: commit, push and submit as `cm submit` does. Where the direct push
/// may have landed, cm runs the `--commit` submit that line names itself (ruling 160).
async fn submitted(
    (held, card, delivery): (&Held, &str, Delivery<'_>),
    summary: String,
    adopt: Vec<String>,
    usage: Option<types::Usage>,
    bounds: Bounds<'_>,
) -> WorkerReport {
    let mut args = SubmitArgs {
        holder: Holder::default(),
        summary: Some(summary),
        adopt,
        commit: None,
        usage: usage.as_ref().map(|u| {
            format!(
                "{}/{}/{}",
                u.input_tokens, u.cached_input_tokens, u.output_tokens
            )
        }),
    };
    let ready = match prepared(held, &args, usage.clone(), bounds).await {
        Err(Pushing::Unsure { said, head }) => {
            eprintln!("cm: {said}");
            args.commit = Some(head.to_string());
            prepared(held, &args, usage.clone(), bounds).await
        }
        ready => ready,
    };
    match ready {
        Ok(ready) => sent(held, ready, &args, delivery)
            .await
            .map(|written| Some((written, Said::Submission)))
            .map_err(|error| (Failure::Report, error.into())),
        Err(Pushing::Cancelled) => Ok(None),
        Err(Pushing::Stop(stop) | Pushing::Unsure { said: stop, .. }) => {
            stopped((held, card), stop, Stop::Work(usage))
                .await
                .map_err(|error| (Failure::Preparation, error))
        }
    }
}

enum Stop<'a> {
    Setup(ReportSite<'a>),
    Work(Option<types::Usage>),
}

/// A stop that leaves no result gives back the claim on `card` with what stopped it.
async fn stopped<T>((held, card): (&Held, &str), stop: Error, phase: Stop<'_>) -> Result<T, Halt> {
    let reason = stop.to_string();
    let (report, site) = match phase {
        Stop::Setup(site) => (Report::setup_release(reason, None), Some(site)),
        Stop::Work(usage) => (Report::release(types::Closing { reason, usage }), None),
    };
    let delivery = Delivery::Worker(None);
    match site {
        Some(site) => delivered_in(held, Signer::Lane, report, delivery, site).await?,
        None => delivered(held, Signer::Lane, report, delivery).await?,
    };
    eprintln!(
        "cm: claim {} is given back with what stopped it",
        held.claim()
    );
    Err(Halt::GivenBack {
        card: card.to_owned(),
        why: stop,
    })
}

/// `cm work --resend`: the report kept in `.cm/unsent.json`, sent as it was kept. A receipt or
/// a refusal is the API's final answer: the file goes and the answer is printed, a refused
/// submission with what it left pushed. With no answer, or a refusal a renewed token or a
/// newer cm may change, the file stays.
async fn resend(ctx: &Ctx, dir: &Path) -> Result<(), Error> {
    let mut kept = Unsent::read(dir)?;
    let path = dir.join(worktree::UNSENT);
    let answer = kept.resend(dir, api::patience()).await;
    if answer.is_err() {
        left(&kept.card, &kept.report);
    }
    match answer {
        Ok(written) => {
            Unsent::remove(dir)?;
            ctx.answer(&written)
        }
        Err(stop @ Error::Landing(_)) => {
            let usage = match &kept.report {
                Report::SubmitResult {
                    body: types::ResultBody::BugResult(bug),
                    ..
                } => bug.usage.clone(),
                _ => None,
            };
            let release = Report::release(types::Closing {
                reason: stop.to_string(),
                usage,
            });
            let closing = Unsent {
                report: release,
                ..kept
            };
            let answer = closing.send(api::patience()).await;
            if matches!(answer, Ok(_) | Err(Error::Refused(_))) {
                Unsent::remove(dir)?;
            }
            if let Err(error) = answer {
                eprintln!("cm: {stop}");
                return Err(error);
            }
            Err(stop)
        }
        Err(Error::Refused(problem)) => {
            Unsent::remove(dir)?;
            Err(Error::Input(format!(
                "refused {problem}: the answer is final, so {} is removed",
                path.display(),
            )))
        }
        Err(error) => {
            eprintln!("cm: {error}");
            Err(Error::Unsent(format!(
                "{} got no final answer; still kept in {}",
                kept.report.route(),
                path.display()
            )))
        }
    }
}
