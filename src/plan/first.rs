//! `card first`: moves a waiting work card ahead of every other waiting card on its lane,
//! one swap at a time with the card just ahead of it, so the cards it passes keep their
//! order; and says what it passed and what can still hold it up.

use serde::Serialize;

use super::{call, swap_with, view, with};
use crate::Ctx;
use crate::api::{
    self,
    types::{self, StateWord},
};
use crate::error::{Error, Unmovable};
use crate::id::Id;

/// What `card first` did, or with `--dry-run` would do.
#[derive(Serialize)]
struct First {
    card: String,
    lane: String,
    dry_run: bool,
    /// The cards it passed, or would pass, in lane order.
    passed: Vec<String>,
    /// The cards being worked on its lane now.
    working: Vec<String>,
    /// The cards it relies on that have not shipped.
    relies_on: Vec<Relied>,
}

#[derive(Serialize)]
struct Relied {
    card: String,
    lane: String,
    state: StateWord,
}

/// The card's lane as read now: the card's view, the waiting work cards seated ahead of
/// it in lane order, and the cards being worked on.
pub(super) struct Lane {
    seen: types::CardView,
    pub(super) ahead: Vec<String>,
    working: Vec<String>,
}

pub async fn first(ctx: &Ctx, card: &Id, dry_run: bool) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let mut lane = read_lane(epoch, card).await?;
    let mut passed = Vec::new();
    if !dry_run {
        'lane: while !lane.ahead.is_empty() {
            // Nearest first: each swap moves the card one seat up and the other one down,
            // so the cards it passes keep their order.
            for other in lane.ahead.iter().rev() {
                let seen = view(epoch, card).await?;
                let sent = call!(
                    with(epoch, "plan")?,
                    edit_card,
                    epoch.as_str(),
                    card.as_str(),
                    &swap_with(&seen, other)
                );
                match sent {
                    Ok(_) => passed.push(other.clone()),
                    // A card claimed since the lane was read no longer needs passing.
                    Err(refused @ Error::Refused(_)) => match state(epoch, other).await? {
                        StateWord::Planned => return Err(refused),
                        _ => {
                            lane = read_lane(epoch, card).await?;
                            continue 'lane;
                        }
                    },
                    Err(error) => return Err(error),
                }
            }
            lane = read_lane(epoch, card).await?;
        }
        passed.reverse();
    }
    let out = First {
        card: lane.seen.line.card.clone(),
        lane: lane.seen.line.lane.clone(),
        dry_run,
        passed: match dry_run {
            true => lane.ahead,
            false => passed,
        },
        working: lane.working,
        relies_on: unshipped(epoch, &lane.seen).await?,
    };
    ctx.show(&out, || plain(&out))
}

/// Reads the card, refuses it unless it is a waiting work card, then reads its lane.
async fn read_lane(epoch: &Id, card: &Id) -> Result<Lane, Error> {
    let seen = view(epoch, card).await?;
    let made_by_cm = match &seen.detail.role {
        types::RoleView::WorkView(_) => None,
        types::RoleView::PreflightView(_) => Some("preflight"),
        types::RoleView::AfterView(_) => Some("gate"),
        types::RoleView::BugView(_) => Some("bug"),
    };
    let why = match (made_by_cm, seen.line.state) {
        (Some(kind), _) => Some(Unmovable::MadeByCm(kind)),
        (None, StateWord::Planned) => None,
        (None, state @ (StateWord::Working | StateWord::Submitted)) => {
            Some(Unmovable::Started(state))
        }
        (None, state @ (StateWord::Shipped | StateWord::Cancelled)) => {
            Some(Unmovable::Finished(state))
        }
    };
    if let Some(why) = why {
        return Err(Error::Unmovable {
            card: seen.line.card,
            why,
        });
    }
    beside(epoch, seen).await
}

/// Reads the lane of the card as `seen`.
pub(super) async fn beside(epoch: &Id, seen: types::CardView) -> Result<Lane, Error> {
    let board = call!(with(epoch, "read")?, get_board, epoch.as_str(), None)?;
    let on_lane = board
        .cards
        .iter()
        .filter(|c| c.lane == seen.line.lane && c.card != seen.line.card);
    let working = on_lane
        .clone()
        .filter(|c| c.state == StateWord::Working)
        .map(|c| c.card.clone())
        .collect();
    // The board gives no seats: each waiting card's view does.
    let mut ahead = Vec::new();
    for line in on_lane.filter(|c| c.state == StateWord::Planned) {
        let other = call!(
            with(epoch, "read")?,
            get_card,
            epoch.as_str(),
            line.card.as_str()
        )?;
        let seat = &other.detail.seat;
        if seat.band == seen.detail.seat.band && seat.position < seen.detail.seat.position {
            ahead.push((seat.position, line.card.clone()));
        }
    }
    ahead.sort();
    Ok(Lane {
        seen,
        ahead: ahead.into_iter().map(|(_, card)| card).collect(),
        working,
    })
}

async fn state(epoch: &Id, card: &str) -> Result<StateWord, Error> {
    let seen = call!(with(epoch, "read")?, get_card, epoch.as_str(), card)?;
    Ok(seen.line.state)
}

/// Each card the work card relies on that has not shipped, with its lane and state.
async fn unshipped(epoch: &Id, seen: &types::CardView) -> Result<Vec<Relied>, Error> {
    let types::RoleView::WorkView(work) = &seen.detail.role else {
        return Ok(Vec::new());
    };
    let mut held = Vec::new();
    for pin in &work.relies_on {
        let (in_epoch, card) = relied_card(&pin.reference).ok_or(Error::BadReply {
            operation: "get_card",
            why: format!("the relied-on pin {} names no card", pin.reference),
        })?;
        let other = call!(with(epoch, "read")?, get_card, in_epoch, card)?;
        if other.line.state != StateWord::Shipped {
            held.push(Relied {
                card: other.line.card,
                lane: other.line.lane,
                state: other.line.state,
            });
        }
    }
    Ok(held)
}

/// The epoch and card a `cmrn:<epoch>:card/<card>@<commit>` reference names.
pub(super) fn relied_card(reference: &str) -> Option<(&str, &str)> {
    let (epoch, rest) = reference.strip_prefix("cmrn:")?.split_once(":card/")?;
    let (card, _) = rest.split_once('@')?;
    Some((epoch, card))
}

fn plain(out: &First) -> String {
    let (card, lane) = (&out.card, &out.lane);
    let mut rows = vec![match (out.passed.is_empty(), out.dry_run) {
        (true, _) => format!("{card} is already first on {lane}"),
        (false, true) => format!(
            "{card} would go first on {lane}, passing {}",
            out.passed.join(" ")
        ),
        (false, false) => format!(
            "{card} is now first on {lane}, having passed {}",
            out.passed.join(" ")
        ),
    }];
    rows.push(match out.working.is_empty() {
        true => format!("nothing is being worked on {lane} now"),
        false => format!("being worked on {lane} now: {}", out.working.join(" ")),
    });
    rows.push(match out.relies_on.is_empty() {
        true => "it relies on no card that has not shipped".to_owned(),
        false => {
            let held: Vec<String> = out
                .relies_on
                .iter()
                .map(|r| format!("{} ({}, {})", r.card, r.lane, r.state))
                .collect();
            format!("it relies on, not yet shipped: {}", held.join(" "))
        }
    });
    rows.join("\n")
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_relied_on_reference_names_its_epoch_and_card() {
        let named = super::relied_card("cmrn:demo:card/card-7@0123");
        assert_eq!(named, Some(("demo", "card-7")));
        assert_eq!(super::relied_card("cmrn::rule/worker@0123"), None);
    }
}
