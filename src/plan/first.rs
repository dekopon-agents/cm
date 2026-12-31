//! `card first`: moves a waiting work card ahead of every other waiting card on its lane,
//! one swap at a time with the card just ahead of it, so the cards it passes keep their
//! order; and says what it passed and what can still hold it up.

use std::collections::HashMap;

use serde::Serialize;

use super::{call, swap_with, view, with};
use crate::Ctx;
use crate::adjudicate::{lane_queue, park_text};
use crate::api::{
    self,
    types::{self, StateWord},
};
use crate::error::{Error, Unmovable};
use crate::id::{Id, same};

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
    #[serde(skip_serializing_if = "Vec::is_empty")]
    waits_on: Vec<types::Wait>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    outside: Vec<types::Outside>,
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
    pub(super) seen: types::CardView,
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
    let relies_on = unshipped(epoch, &lane.seen).await?;
    let line = lane.seen.line;
    let out = First {
        card: line.card,
        lane: line.lane,
        dry_run,
        passed: match dry_run {
            true => lane.ahead,
            false => passed,
        },
        working: lane.working,
        relies_on,
        waits_on: line.waits_on,
        outside: line.outside.into_iter().filter(|wait| !wait.met).collect(),
    };
    ctx.show(&out, || plain(&out))
}

/// Only a waiting work card can go first.
async fn read_lane(epoch: &Id, card: &Id) -> Result<Lane, Error> {
    let lane = beside(epoch, card).await?;
    let seen = &lane.seen;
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
            card: lane.seen.line.card,
            why,
        });
    }
    Ok(lane)
}

/// A claim, move or replacement can fall between reads. Refresh the target too,
/// since its state, lane or seat may have changed.
pub(super) async fn beside(epoch: &Id, card: &Id) -> Result<Lane, Error> {
    match read_once(epoch, card).await {
        Err(Error::LaneChanged { .. }) => read_once(epoch, card).await,
        result => result,
    }
}

async fn read_once(epoch: &Id, card: &Id) -> Result<Lane, Error> {
    let mut lane = Lane {
        seen: view(epoch, card).await?,
        ahead: Vec::new(),
        working: Vec::new(),
    };
    let seen = &lane.seen;
    if seen.line.state != StateWord::Planned
        || !matches!(seen.detail.role, types::RoleView::WorkView(_))
    {
        return Ok(lane);
    }

    let changed = |card: &str| Error::LaneChanged {
        lane: seen.line.lane.clone(),
        card: card.to_owned(),
    };
    let board = call!(with(epoch, "read")?, get_board, epoch.as_str(), None)?;
    // Keep the board's spelling and working order. Even a claimable card
    // can still be working if its lease has lapsed.
    let mut live = HashMap::new();
    let mut planned = 0;
    for line in board
        .cards
        .into_iter()
        .filter(|c| same(&c.lane, &seen.line.lane))
    {
        if line.state == StateWord::Working {
            lane.working.push(line.card.clone());
        } else if line.state == StateWord::Planned {
            planned += 1;
        }
        live.insert(line.card.to_ascii_lowercase(), line);
    }
    let id = seen.line.card.to_ascii_lowercase();
    if live
        .get(&id)
        .is_none_or(|line| line.state != StateWord::Planned)
    {
        return Err(changed(&seen.line.card));
    }
    if planned == 1 {
        return Ok(lane);
    }

    // Consume each board entry once so an arrival or a departure forces a fresh read.
    let queue = lane_queue(epoch, &seen.line.lane).await?;
    let target = &seen.detail.seat;
    let mut ahead = Vec::new();
    for row in queue.cards {
        let line = live
            .remove(&row.card.to_ascii_lowercase())
            .ok_or_else(|| changed(&row.card))?;
        // A worker can submit or a review can return a submission for fixes.
        let submitted = matches!(row.hold, Some(types::HoldView::SubmittedHold(_)));
        if submitted != (line.state == StateWord::Submitted) {
            return Err(changed(&line.card));
        }
        if line.state != StateWord::Planned {
            continue;
        }
        if matches!(row.hold, Some(types::HoldView::LeasedHold(_))) {
            return Err(changed(&line.card));
        }
        if same(&line.card, &seen.line.card) {
            if row.seat.band != target.band || row.seat.position != target.position {
                return Err(changed(&line.card));
            }
        } else if row.seat.band == target.band && row.seat.position < target.position {
            ahead.push((row.seat.position, line.card));
        }
    }
    if let Some(missing) = live.values().next() {
        return Err(changed(&missing.card));
    }
    ahead.sort();
    lane.ahead = ahead.into_iter().map(|(_, card)| card).collect();
    Ok(lane)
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
    for wait in &out.waits_on {
        if !out.relies_on.iter().any(|r| same(&r.card, &wait.card)) {
            rows.push(format!("it still waits for {} on {}", wait.card, wait.lane));
        }
    }
    for wait in &out.outside {
        let version = wait
            .version
            .as_ref()
            .map_or(String::new(), |v| format!(" {v}"));
        rows.push(
            match (&wait.after, &wait.released, &wait.live, park_text(wait)) {
                (Some(after), _, _, _) => format!("it still waits until {after}"),
                (_, Some(row), _, _) => format!("it still waits for {row}{version} to be released"),
                (_, _, Some(row), _) => format!("it still waits for {row}{version} to go live"),
                (_, _, _, Some(park)) => format!("it is {park}"),
                _ => "it still waits for an outside condition".to_owned(),
            },
        );
        for fact in &wait.facts {
            let mut reading = format!("  {}: {}", fact.repo, fact.answer);
            if let Some(reason) = &fact.reason {
                reading.push_str(&format!(" ({reason})"));
            }
            if let Some(last) = &fact.last {
                if let Some(seen) = &last.seen {
                    reading.push_str(&format!(", last saw {seen}"));
                } else if let Some(reason) = &last.reason {
                    reading.push_str(&format!(", last check: {reason}"));
                }
            }
            rows.push(reading);
        }
    }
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
