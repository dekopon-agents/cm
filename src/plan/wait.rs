//! A wait follows one work card in one lineage. Nothing survives the invocation.

use std::process::ExitCode;

use tokio::time::{Instant, sleep_until};

use super::{trail, view};
use crate::Ctx;
use crate::adjudicate::park_text;
use crate::api::types::{CardView, RoleView, StateView, StateWord, TransitionView, VerbWord};
use crate::error::Error;
use crate::id::{Id, same};
use crate::lanes::DISPUTES;
use crate::line::bug_subject;

pub const WAIT_HELP: &str = "cm card wait --card sample
  One card read now and every 60 seconds while pending.
  Exit 0 shipped, 3 returned for repair or merge, 4 stopped, 1 error, 2 usage error.";

enum Outcome {
    Shipped,
    Returned(String),
    Stopped(String),
}

struct Cursor {
    lineage: String,
    seq: Option<u64>,
}

pub async fn wait(ctx: &Ctx, card: &Id) -> Result<ExitCode, Error> {
    let epoch = ctx.epoch()?;
    let mut previous = None;
    loop {
        let next = Instant::now() + crate::watch::interval();
        let seen = view(epoch, card).await?;
        if let Some(result) = outcome(card, &seen, previous.as_ref())? {
            let (outcome, reason, code) = match result {
                Outcome::Shipped => ("shipped", format!("shipped on {}", seen.line.lane), 0),
                Outcome::Returned(why) => ("returned", why, 3),
                Outcome::Stopped(why) => ("stopped", why, 4),
            };
            ctx.answer(
                &serde_json::json!({"card":seen.line.card,"outcome":outcome,"reason":reason}),
            )?;
            return Ok(ExitCode::from(code));
        }
        previous = Some(Cursor {
            lineage: seen.lineage,
            seq: seen.transitions.last().map(|row| row.seq),
        });
        sleep_until(next).await;
    }
}

fn outcome(
    card: &Id,
    seen: &CardView,
    previous: Option<&Cursor>,
) -> Result<Option<Outcome>, Error> {
    let line = &seen.line;
    let unread = |why: &str| {
        Error::Input(format!(
            "cannot wait for {card}: {why}. Check cm card show --card {card} before waiting again"
        ))
    };
    if !same(card.as_str(), &line.card) {
        return Err(unread(&format!("the API answered for {}", line.card)));
    }
    if previous.is_some_and(|prior| prior.lineage != seen.lineage) {
        return Err(unread("the epoch lineage changed"));
    }
    if !matches!(seen.detail.role, RoleView::WorkView(_)) {
        return Err(Error::Input(format!(
            "{card} is not a work card. Give --card the work card id"
        )));
    }
    match (line.state, &seen.detail.standing) {
        (StateWord::Shipped, StateView::DoneView(_) | StateView::ForcedView(_)) => {
            return Ok(Some(Outcome::Shipped));
        }
        (StateWord::Cancelled, StateView::CancelledView(mark)) => {
            return Ok(Some(Outcome::Stopped(format!(
                "cancelled{}",
                super::destination(mark)
            ))));
        }
        (StateWord::Planned, StateView::Nothing(_))
        | (StateWord::Working, StateView::ClaimView(_))
        | (StateWord::Submitted, StateView::OpenView(_)) => {}
        _ => return Err(unread("the card state and standing disagree")),
    }
    if let Some(bug) = line.waits_on.iter().find(|wait| {
        same(&wait.lane, DISPUTES)
            && bug_subject(&wait.card).is_some_and(|id| same(&id, &line.card))
    }) {
        return Ok(Some(Outcome::Stopped(format!(
            "blocked by {} on {}",
            bug.card, bug.lane
        ))));
    }
    if let Some(park) = line.outside.iter().find_map(park_text) {
        return Ok(Some(Outcome::Stopped(park)));
    }

    let rows = &seen.transitions;
    let after = previous.and_then(|prior| prior.seq);
    if !rows.is_sorted_by(|a, b| a.seq < b.seq)
        || rows.last().map(|row| row.seq) < after
        || rows.last().is_some_and(|row| row.to.state != line.state)
        || (rows.is_empty() && seen.transitions_from.is_none())
    {
        return Err(unread("missing or inconsistent card transitions"));
    }
    let returned = match previous {
        // Edits can follow a return. A claim and release, however, end that wait.
        None if line.state == StateWord::Planned => rows
            .iter()
            .rev()
            .find(|row| {
                row.from
                    .as_ref()
                    .is_some_and(|from| from.state != row.to.state)
            })
            .filter(|row| sent_back(row)),
        None => None,
        Some(_) => rows
            .iter()
            .find(|row| Some(row.seq) > after && sent_back(row)),
    };
    Ok(returned.map(|row| {
        let mut reason = format!("back on {}", row.to.lane);
        if let Some(why) = row.why.as_ref().and_then(trail::cause) {
            reason.push_str(&format!(": {why}"));
        }
        Outcome::Returned(reason)
    }))
}

fn sent_back(row: &TransitionView) -> bool {
    row.to.state == StateWord::Planned
        && row.from.as_ref().is_some_and(|from| from.state == StateWord::Submitted)
        // A forced verdict can finish a stage. A forced release can also close a
        // submission, but carries no gate judgement.
        && (row.verb == VerbWord::Verdict
            || row.verb == VerbWord::Force && row.why.as_ref().is_some_and(|why| !why.gates.is_empty()))
}
