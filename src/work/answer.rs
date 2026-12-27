//! Answer on the person's lane without a worktree or a card edit.

use super::{
    ClaimArgs, Held, Report, Signer, bug_report, commit_revision, shell_word, submission, take,
};
use crate::api::{self, types};
use crate::error::Error;
use crate::id::{Id, same};
use crate::lanes::DISPUTES;
use crate::reason::{Decision, Flag, Reason};
use crate::telemetry::{Launch, Reserved};
use crate::{Ctx, plan};
use types::{ClaimReply, RoleView, StateView, StateWord};

#[derive(clap::Args)]
pub(crate) struct Args {
    #[arg(long)]
    card: Id,
    /// Resume or replace a card's bug, or ship a work card.
    #[arg(value_enum)]
    word: Word,
    /// The commit at which the answer is recorded. For replace it must match the newest
    /// front child's registered commit.
    #[arg(long)]
    commit: String,
    /// The answer, kept as a claim note. Required. With resume or replace it is one line,
    /// and the result's reason in the card's history too.
    #[arg(long)]
    summary: Option<String>,
    /// Resume the answer under an existing launch.
    #[arg(long)]
    launch: Option<Id>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum Word {
    Resume,
    Replace,
    Ship,
}

/// Validate the read before recording a start or claiming. A replay uses the selector
/// of the original claim, which may have named a parent or named no card at all.
fn selector(
    epoch: &Id,
    lane: &Id,
    args: &Args,
    seen: &types::CardView,
) -> Result<Option<Id>, Error> {
    let line = &seen.line;
    let refuse = |why| {
        Error::Input(format!(
            "card {} on {}: {}. {why}",
            args.card, line.lane, line.state,
        ))
    };
    if !same(&line.lane, lane.as_str()) {
        return Err(refuse(format!("cm answer requires the {lane} lane")));
    }
    let (replay, named) = match (line.state, &seen.detail.standing, &args.launch) {
        (StateWord::Planned, _, _) => (None, Some(args.card.clone())),
        (StateWord::Working, StateView::ClaimView(claim), Some(launch))
            if same(&claim.launch, launch.as_str()) =>
        {
            let named = claim
                .named
                .as_deref()
                .map(str::parse)
                .transpose()
                .map_err(|why| Error::BadReply {
                    operation: "get_card",
                    why,
                })?;
            (Some(launch), named)
        }
        _ => {
            return Err(refuse(
                "expected a planned card or the launch holding it".to_owned(),
            ));
        }
    };
    match (&seen.detail.role, args.word) {
        (RoleView::BugView(_), _) if line.subject_lane.is_some() => {
            let mut claim = format!("cm --epoch {epoch} claim --lane {lane}");
            if let Some(launch) = replay {
                claim.push_str(&format!(" --launch {launch}"));
            }
            if let Some(card) = &named {
                claim.push_str(&format!(" --card {card}"));
            }
            let commit = shell_word(&args.commit);
            return Err(refuse(format!(
                "give a lane's bug card a result with the claim ID from the first command:\n\
                 {claim}\n\
                 cm --epoch {epoch} bug-result --lane {lane} --claim <claim-id> --commit {commit}"
            )));
        }
        (RoleView::BugView(_), _) if line.subject.is_none() => {
            return Err(Error::BadReply {
                operation: "get_card",
                why: format!(
                    "bug card {} has neither subject nor subject_lane",
                    args.card
                ),
            });
        }
        (RoleView::BugView(_), Word::Ship) => {
            return Err(refuse("use resume or replace for a card's bug".to_owned()));
        }
        (RoleView::WorkView(_), Word::Resume | Word::Replace) => {
            return Err(refuse("use ship for a work card".to_owned()));
        }
        (RoleView::PreflightView(_) | RoleView::AfterView(_), _) => {
            return Err(refuse("use cm verdict for a gate card".to_owned()));
        }
        (RoleView::WorkView(_), Word::Ship)
            if args
                .summary
                .as_deref()
                .is_none_or(|text| text.trim().is_empty()) =>
        {
            return Err(refuse("ship requires --summary".to_owned()));
        }
        (RoleView::WorkView(_), Word::Ship)
        | (RoleView::BugView(_), Word::Resume | Word::Replace) => {}
    }
    Ok(named)
}

pub(crate) async fn run(ctx: &Ctx, args: Args) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let seen = plan::view(epoch, &args.card).await?;
    let lane: Id = DISPUTES.parse().map_err(Error::Input)?;
    let card = selector(epoch, &lane, &args, &seen)?;
    let reason = || Reason::given(Flag::Summary, args.summary.clone());
    let body = match args.word {
        Word::Resume => {
            let (word, reason) = (types::RemedyWord::Resume, reason()?);
            bug_report(Some(Decision { word, reason }), args.commit, None)
        }
        Word::Replace => {
            let bug = args.card.as_str();
            super::replacement(epoch, bug, Some(&args.commit), reason()?, None).await?
        }
        Word::Ship => submission(commit_revision(args.commit), Vec::new(), None),
    };
    if let Some(launch) = &args.launch {
        eprintln!("cm: claiming as launch {launch}");
    }
    let launch = super::Launch::resolve(args.launch)?;
    let claim = ClaimArgs {
        lane,
        launch: None,
        card,
        base: None,
        worktree: None,
        direct: false,
    };
    let taken = take(ctx, &claim, &launch, super::Take::Claim, None, None, &[]).await?;
    let claimed = match taken.reply {
        Some(ClaimReply::Claimed(claimed)) => claimed,
        Some(ClaimReply::Capped(capped)) => {
            return Err(Error::Input(format!(
                "nothing claimed: filed {}",
                capped.bugs.join(" ")
            )));
        }
        None => {
            return Err(Error::Input(format!(
                "nothing claimable on {} for {}",
                claim.lane, args.card
            )));
        }
    };
    let held = Held::Bare {
        epoch: epoch.clone(),
        lane: claim.lane,
        claim: claimed.claim,
        launch: Some(taken.launch),
        card_kind: Some(claimed.card_kind),
    };
    let launch = Launch {
        card: Some(&claimed.card),
        ..held.launch(None)
    };
    if !same(&claimed.card, args.card.as_str()) {
        let error = Error::AnswerClaimMismatch {
            expected: args.card.to_string(),
            claimed: claimed.card.clone(),
        };
        return Err(release(&held, launch, Step::Check, FailedWrite::from(error)).await);
    }
    let noted = if let Some(summary) = args.summary {
        if let Err(error) = held.add_note(summary).await {
            return Err(release(&held, launch, Step::Note, FailedWrite::from(error)).await);
        }
        true
    } else {
        false
    };
    match send_report(&held, launch, Report::result(body)).await {
        Ok(receipt) => ctx.answer(&receipt),
        Err(error) => Err(release(&held, launch, Step::Result { noted }, error).await),
    }
}

enum Step {
    Check,
    Note,
    Result { noted: bool },
}

struct FailedWrite {
    error: Error,
    confirmation: Confirmation,
}

enum Confirmation {
    NoReceipt,
    NoWrite,
}

impl From<Error> for FailedWrite {
    fn from(error: Error) -> Self {
        // A reply outside the document stops retries but gives no usable receipt.
        let confirmation = if error.retried()
            || matches!(error, Error::BadReply { .. } | Error::UnknownKey { .. })
        {
            Confirmation::NoReceipt
        } else {
            Confirmation::NoWrite
        };
        Self {
            error,
            confirmation,
        }
    }
}

async fn send_report(
    held: &Held,
    launch: Launch<'_>,
    report: Report,
) -> Result<types::Written, FailedWrite> {
    let mut retried = false;
    let trace = Reserved::new();
    let result = trace
        .scope(api::patiently_with(
            || report.send(held, Signer::Lane, launch.card),
            || retried = true,
        ))
        .await;
    report.trace(&trace, launch, result.is_ok());
    result.map_err(|error| {
        let mut failure = FailedWrite::from(error);
        if retried {
            failure.confirmation = Confirmation::NoReceipt;
        }
        failure
    })
}

async fn release(held: &Held, launch: Launch<'_>, step: Step, failed: FailedWrite) -> Error {
    let stopped = failed.error;
    let unconfirmed = matches!(failed.confirmation, Confirmation::NoReceipt);
    let claim = held.claim();
    let step_name = match step {
        Step::Check => "claim check",
        Step::Note => "summary note",
        Step::Result { .. } => "answer report",
    };
    eprintln!("cm: claim {claim}. The {step_name} failed.");
    match step {
        Step::Result { noted: true } => eprintln!("cm: the summary was recorded"),
        Step::Note if unconfirmed => eprintln!("cm: the summary may have been recorded"),
        _ => (),
    }
    // Keep the same reason in the release and its single-line retry command.
    let reason = format!("{step_name} failed: {stopped}")
        .replace('\r', "\\r")
        .replace('\n', "\\n");
    let body = types::Closing {
        reason: reason.clone(),
        usage: None,
    };
    match send_report(held, launch, Report::release(body)).await {
        Ok(_) => {
            eprintln!("cm: released claim {claim}");
            stopped
        }
        Err(release) => {
            if matches!(step, Step::Result { .. }) && unconfirmed {
                eprintln!("cm: the answer may have been recorded");
            }
            // A closed claim confirms there is nothing left to release, even after a lost reply.
            let closed = matches!(
                release.error,
                Error::Refused(types::Problem::ClaimClosed(_))
            );
            let retry =
                (matches!(release.confirmation, Confirmation::NoReceipt) && !closed).then(|| {
                    let launch = launch
                        .id
                        .map_or_else(String::new, |id| format!(" --launch {id}"));
                    format!(
                        "cm --epoch {} release --lane {} --claim {}{launch} --reason {}",
                        held.epoch(),
                        held.lane(),
                        shell_word(claim),
                        shell_word(&reason),
                    )
                });
            Error::AnswerRelease {
                stopped: Box::new(stopped),
                release: Box::new(release.error),
                retry,
            }
        }
    }
}
