//! `card create --replaces`: a new card in the place of planned ones, in one write. The API
//! judges it whole; cm reads each named card's pin for it, and after a refusal reads them
//! again to say what stands in the way.

use std::fmt;

use serde::Serialize;

use super::first::{beside, relied_card};
use super::{call, claimed, view};
use crate::Ctx;
use crate::api::{
    self, Client,
    types::{self, StateWord},
};
use crate::error::Error;
use crate::id::Id;
use crate::line::clock;
use crate::reason::{Flag, Reason};

/// The planned cards a new one takes the place of, and why.
#[derive(clap::Args)]
pub struct Replaces {
    /// A waiting card the new one takes the place of. Give it once for each card.
    ///
    /// One write, so no agent can claim an old card in between. The new card starts again at
    /// preflight and takes the place in line of the earliest card it replaces. The old cards
    /// keep their files and history.
    ///
    /// Each card must be waiting, never claimed, with no bug card on it, and in the new card's
    /// repository. The preflight is a new one even if `cm card check` accepted the draft. Cards
    /// that waited on an old one wait on the new one. Needs --reason.
    #[arg(long, value_name = "CARD")]
    replaces: Vec<Id>,
    /// Why the new card replaces them, in one line, kept in the history of each.
    #[arg(long, requires = "replaces")]
    reason: Option<String>,
}

/// `--replaces` and its reason, both given.
pub(super) struct Asked {
    cards: Vec<Id>,
    reason: Reason,
}

impl Replaces {
    /// `None` without `--replaces`.
    pub(super) fn asked(self) -> Result<Option<Asked>, Error> {
        if self.replaces.is_empty() {
            return Ok(None);
        }
        Ok(Some(Asked {
            cards: self.replaces,
            reason: Reason::given(Flag::Reason, self.reason)?,
        }))
    }
}

/// The named cards as read, each with the pin that goes in the request.
pub(super) struct Read {
    cards: Vec<(Id, types::Pin)>,
    reason: Reason,
}

impl Asked {
    /// Reads each card's pin, and refuses before anything is pushed when one can't be replaced
    /// for certain. A cancelled card is no such one: after a lost reply the cards read as
    /// replaced already, and the same request again gets the first answer.
    pub(super) async fn read(self, epoch: &Id) -> Result<Read, Error> {
        let (mut cards, mut ways) = (Vec::new(), Vec::new());
        for card in self.cards {
            let seen = match view(epoch, &card).await {
                Ok(seen) => seen,
                Err(why @ Error::Refused(_)) => {
                    ways.push(InTheWay::Unread {
                        card,
                        why: Box::new(why),
                    });
                    continue;
                }
                Err(why) => return Err(why),
            };
            if seen.line.state == StateWord::Working {
                ways.push(InTheWay::worked(&seen));
                continue;
            }
            match seen.detail.role {
                types::RoleView::WorkView(work) => cards.push((card, work.file)),
                types::RoleView::PreflightView(_)
                | types::RoleView::AfterView(_)
                | types::RoleView::BugView(_) => ways.push(InTheWay::NotWork { card }),
            }
        }
        match ways.is_empty() {
            true => Ok(Read {
                cards,
                reason: self.reason,
            }),
            false => Err(NotReplaced::Unsent(ways).into()),
        }
    }
}

impl From<NotReplaced> for Error {
    fn from(why: NotReplaced) -> Self {
        Self::NotReplaced(Box::new(why))
    }
}

/// What keeps a named card from being replaced.
#[derive(Debug)]
pub enum InTheWay {
    /// A worker has it.
    Worked {
        card: String,
        lane: String,
        /// `None` when its history doesn't hold the claim.
        claimed: Option<u64>,
    },
    /// Its file is not the one read for the request.
    Moved {
        card: Id,
    },
    /// A preflight, gate or bug card, which has no file.
    NotWork {
        card: Id,
    },
    Unread {
        card: Id,
        why: Box<Error>,
    },
}

impl InTheWay {
    fn worked(seen: &types::CardView) -> Self {
        Self::Worked {
            card: seen.line.card.clone(),
            lane: seen.line.lane.clone(),
            claimed: claimed(seen),
        }
    }
}

impl fmt::Display for InTheWay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Worked {
                card,
                lane,
                claimed,
            } => {
                let when = claimed.map_or(String::new(), |at| format!("{} ", clock(at)));
                write!(
                    f,
                    "{card} is being built (claimed {when}by {lane}). Wait for it, or leave it out of --replaces"
                )
            }
            Self::Moved { card } => write!(
                f,
                "{card} moved to a newer file. Read it with cm card show --card {card}, then run this again"
            ),
            Self::NotWork { card } => write!(
                f,
                "{card} is not a work card: only a waiting work card is replaced. Leave it out of --replaces"
            ),
            Self::Unread { card, why } => write!(f, "{card} can't be read: {why}"),
        }
    }
}

/// Where the new card's file is on origin's main.
#[derive(Debug)]
pub struct Held {
    path: String,
    commit: String,
}

/// Why `card create --replaces` replaced nothing, or can't tell.
#[derive(Debug)]
pub enum NotReplaced {
    /// Seen before anything was pushed or sent.
    Unsent(Vec<InTheWay>),
    /// The API refused the request, and what the cards read as after it.
    Refused {
        ways: Vec<InTheWay>,
        why: Box<Error>,
        file: Held,
    },
    /// The request was sent, and no answer says whether it was taken.
    Unanswered {
        card: Id,
        why: Box<Error>,
        file: Held,
    },
}

impl fmt::Display for NotReplaced {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsent(ways) => {
                for way in ways {
                    writeln!(f, "{way}")?;
                }
                f.write_str("Nothing was pushed or registered, and no card changed")
            }
            Self::Refused {
                ways,
                why,
                file: Held { path, commit },
            } => {
                for way in ways {
                    writeln!(f, "{way}")?;
                }
                write!(
                    f,
                    "{why}\nNo card changed. origin's main holds {path} at {commit}. To register it as it is, \
                     run the same command again. To change it, commit the new version with --trailer \
                     '{}', push to main and give that commit with --at",
                    crate::git::EXPLICIT
                )
            }
            Self::Unanswered {
                card,
                why,
                file: Held { path, commit },
            } => write!(
                f,
                "{why}\nWhether {card} was registered is not known. Run the same command again: it is \
                 registered once, and a repeat gets the first answer. origin's main holds {path} at {commit}"
            ),
        }
    }
}

/// The API's answer, and where the new card is in line.
#[derive(Serialize)]
struct Made<'a> {
    #[serde(flatten)]
    written: &'a types::Written,
    /// `None` when it could not be read.
    place: Option<Place>,
}

#[derive(Serialize)]
struct Place {
    lane: String,
    state: StateWord,
    /// The waiting cards ahead of it on its lane, first to last, while it waits itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    ahead: Option<Vec<String>>,
}

impl Read {
    /// Sends the one request, and prints what became true.
    pub(super) async fn send(
        self,
        ctx: &Ctx,
        plan: &Client,
        card: &Id,
        new: types::CardBody,
    ) -> Result<(), Error> {
        let epoch = ctx.epoch()?;
        let Self { cards, reason } = self;
        let file = Held {
            path: new.file.path.clone(),
            commit: new.file.commit.clone(),
        };
        let body = types::SupersedeBody {
            file: new.file,
            follows: new.follows,
            lane: new.lane,
            reason: reason.into_text(),
            replaces: cards.iter().map(|(_, pin)| pin.clone()).collect(),
        };
        let sent = call!(plan, supersede_cards, epoch.as_str(), card.as_str(), &body);
        let written = match sent {
            Ok(written) => written,
            Err(why @ Error::Refused(_)) => {
                return Err(NotReplaced::Refused {
                    ways: changed(epoch, cards).await,
                    why: Box::new(why),
                    file,
                }
                .into());
            }
            Err(why @ (Error::Token(_) | Error::Upgrade { .. })) => {
                return Err(NotReplaced::Refused {
                    ways: Vec::new(),
                    why: Box::new(why),
                    file,
                }
                .into());
            }
            Err(why) => {
                return Err(NotReplaced::Unanswered {
                    card: card.clone(),
                    why: Box::new(why),
                    file,
                }
                .into());
            }
        };
        let types::Receipt::Superseded(receipt) = &written.receipt else {
            return Err(Error::BadReply {
                operation: "supersede_cards",
                why: "its receipt is not of cards replaced".to_owned(),
            });
        };
        // The cards are replaced: a failed read now takes nothing back.
        let place = match place(epoch, card).await {
            Ok(place) => Some(place),
            Err(why) => {
                eprintln!("cm: {card} is registered, and its place in line can't be read: {why}");
                None
            }
        };
        let made = Made {
            written: &written,
            place,
        };
        ctx.show(&made, || plain(receipt, made.place.as_ref()))
    }
}

/// The named cards that read otherwise now than when the request was made: claimed, or at
/// another file. A card that can't be read is said, and the API's refusal names it anyway.
async fn changed(epoch: &Id, cards: Vec<(Id, types::Pin)>) -> Vec<InTheWay> {
    let mut ways = Vec::new();
    for (card, sent) in cards {
        let seen = match view(epoch, &card).await {
            Ok(seen) => seen,
            Err(why) => {
                eprintln!("cm: {card} can't be read again: {why}");
                continue;
            }
        };
        if seen.line.state == StateWord::Working {
            ways.push(InTheWay::worked(&seen));
        } else if let types::RoleView::WorkView(work) = &seen.detail.role
            && (work.file.reference != sent.reference || work.file.hash != sent.hash)
        {
            ways.push(InTheWay::Moved { card });
        }
    }
    ways
}

/// The card's lane and state, and while it waits, the cards ahead of it. On a repeated request
/// it may have been claimed since.
async fn place(epoch: &Id, card: &Id) -> Result<Place, Error> {
    let seen = view(epoch, card).await?;
    let (lane, state) = (seen.line.lane.clone(), seen.line.state);
    let ahead = match state {
        StateWord::Planned => Some(beside(epoch, seen).await?.ahead),
        StateWord::Working | StateWord::Submitted | StateWord::Shipped | StateWord::Cancelled => {
            None
        }
    };
    Ok(Place { lane, state, ahead })
}

/// The id of the card a pin's reference names.
pub(super) fn id(pin: &types::Pin) -> &str {
    relied_card(&pin.reference).map_or(&pin.reference, |(_, card)| card)
}

fn plain(receipt: &types::ReceiptSuperseded, place: Option<&Place>) -> String {
    let card = &receipt.card;
    let mut rows = vec![match place {
        None => format!("{card} is registered"),
        Some(Place { lane, state, ahead }) => match ahead.as_ref().map(Vec::len) {
            None => format!("{card} is registered on {lane}: {state}"),
            Some(0) => format!("{card} is registered on {lane}, first in line"),
            Some(n) => format!("{card} is registered on {lane}, number {} in line", n + 1),
        },
    }];
    rows.extend(receipt.replaced.iter().map(|pin| {
        let at = pin.reference.rsplit_once('@');
        let at = at.map_or(String::new(), |(_, commit)| {
            format!(", whose file was at {commit}")
        });
        format!("it replaced {}{at}", id(pin))
    }));
    rows.push(match receipt.waiting.is_empty() {
        true => "no card waited on what it replaced".to_owned(),
        false => format!("now waiting on {card}: {}", receipt.waiting.join(" ")),
    });
    rows.join("\n")
}
