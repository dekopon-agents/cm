//! What a scan reads of every epoch, and the line a landed card is on. The scan reaches back
//! over cards registered before a version said which card it follows, so it knows a line by
//! its cards' ids and bug cards too.

use std::collections::BTreeSet;

use crate::api;
use crate::api::types::{Board, EventView, Logged, Receipt, VerbWord};
use crate::error::Error;
use crate::id::{Id, same};
use crate::line::{bug_subject, no_such_epoch, person};
use crate::plan::{call, with};
use crate::tokens;

/// One epoch as read: its events and its board.
pub(super) struct Epoch {
    pub(super) name: Id,
    pub(super) events: Vec<Logged>,
    pub(super) board: Board,
}

/// Every epoch with a read token in the token folder, all read with `epoch`'s. One whose
/// events were pruned has no landed cards left to find: it is named and passed over, since it
/// will never have them again.
pub(super) async fn read(epoch: &Id) -> Result<Vec<Epoch>, Error> {
    let client = with(epoch, "read")?;
    let mut epochs = Vec::new();
    for name in tokens::readable()? {
        epochs.extend(one(&client, &name).await?);
    }
    Ok(epochs)
}

/// One epoch's events and board, read; `None` when they were pruned, and when the API knows no
/// such epoch: a token folder left over.
async fn one(client: &api::Client, name: &Id) -> Result<Option<Epoch>, Error> {
    let unread = |why: Error| {
        Error::Input(format!(
            "epoch {name} can't be read, so its landed cards can't be found: {why}"
        ))
    };
    let events = match call!(client, list_events, name.as_str(), None, None, None) {
        Ok(events) => events.entries,
        Err(error) if no_such_epoch(&error) => return Ok(None),
        Err(error) => return Err(unread(error)),
    };
    if events.iter().any(|e| e.verb == VerbWord::Prune) {
        eprintln!("cm: epoch {name}'s events were pruned, so none of its cards are scanned");
        return Ok(None);
    }
    let board = call!(client, get_board, name.as_str(), None).map_err(unread)?;
    Ok(Some(Epoch {
        name: name.clone(),
        events,
        board,
    }))
}

/// `id` with one trailing `-<digits>` removed, lowercased: the line's name.
fn stem(id: &str) -> String {
    let id = id.to_ascii_lowercase();
    match id.rsplit_once('-') {
        Some((head, n))
            if !head.is_empty() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) =>
        {
            head.to_owned()
        }
        Some(_) | None => id,
    }
}

/// A card's create event: the card, and what it was made from.
struct Created<'a> {
    card: &'a str,
    /// The card it says it follows.
    follows: Option<&'a str>,
    parent: Option<&'a str>,
}

/// The cards the epochs' events created off the people's lanes, by the lane each is on now or
/// was created on, and the ids of all of them.
fn created(epochs: &[Epoch]) -> (Vec<Created<'_>>, BTreeSet<String>) {
    let (mut made, mut ids) = (Vec::new(), BTreeSet::new());
    for epoch in epochs {
        for row in &epoch.events {
            let (card, lane, follows, parent) = match (&row.event, &row.receipt) {
                (Some(EventView::CreateView(event)), Some(Receipt::Created(receipt))) => {
                    (&receipt.card, &event.lane, &event.follows, &event.parent)
                }
                (Some(EventView::SupersedeView(event)), Some(Receipt::Superseded(receipt))) => {
                    let new = &event.create;
                    (&receipt.card, &new.lane, &new.follows, &new.parent)
                }
                _ => continue,
            };
            ids.insert(card.to_ascii_lowercase());
            let mut live = epoch.board.cards.iter();
            let lane = live.find(|l| same(&l.card, card)).map_or(lane, |l| &l.lane);
            if !person(lane) {
                made.push(Created {
                    card,
                    follows: follows.as_deref(),
                    parent: parent.as_ref().map(|p| p.card.as_str()),
                });
            }
        }
    }
    (made, ids)
}

/// The line: the stems of its versions' ids.
pub(super) struct Line {
    stems: BTreeSet<String>,
}

impl Line {
    /// The line of `card`. A card that follows a version joins it, and so does a child under a
    /// bug card on one, and the line of a version made either way, until nothing more does. A
    /// bug card's subject joins only when it is a card the epochs created: a fault's bug card
    /// is on a lane.
    pub(super) fn find(epochs: &[Epoch], card: &str) -> Self {
        let (created, ids) = created(epochs);
        let mut stems = BTreeSet::from([stem(card)]);
        loop {
            let before = stems.len();
            for made in &created {
                let child = stem(made.card);
                let bug = made.parent.and_then(bug_subject);
                let from = [
                    made.follows.map(stem),
                    bug.filter(|s| ids.contains(s)).map(|s| stem(&s)),
                ];
                for from in from.into_iter().flatten() {
                    if stems.contains(&child) || stems.contains(&from) {
                        stems.insert(child.clone());
                        stems.insert(from);
                    }
                }
            }
            if stems.len() == before {
                return Self { stems };
            }
        }
    }

    /// Whether `card` is one of the line's versions, by its id.
    pub(super) fn holds(&self, card: &str) -> bool {
        self.stems.contains(&stem(card))
    }
}
