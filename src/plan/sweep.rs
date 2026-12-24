//! `card repin --behind`: every planned work card whose file on the ledger's main is not the
//! one it is pinned to, re-pinned to main's.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use serde::Serialize;

use super::{call, pinned_at, with};
use crate::Ctx;
use crate::api::{
    self, Client,
    types::{self, StateWord},
};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::Id;
use crate::line::no_such_epoch;
use crate::reason::{Flag, Reason};

/// One line of the sweep. A card is `<epoch>:<card>`.
#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "kebab-case")]
enum Found {
    /// With `--dry-run`, what would be re-pinned.
    Repinned {
        card: String,
        from: Oid,
        to: Oid,
        changed: Oid,
    },
    Refused {
        card: String,
        why: String,
    },
    Started {
        card: String,
        state: StateWord,
    },
    Gone {
        card: String,
    },
    /// Pinned to a commit pushed after the sweep's fetch: main as fetched is the older text.
    Newer {
        card: String,
        pin: Oid,
    },
    NoSuchEpoch {
        epoch: Id,
    },
}

impl fmt::Display for Found {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Repinned {
                card,
                from,
                to,
                changed,
            } => write!(f, "repinned {card} {from} -> {to} (changed at {changed})"),
            Self::Refused { card, why } => write!(f, "{card}: not re-pinned: {why}"),
            Self::Started { card, state } => write!(
                f,
                "{card}: file moved on main while {state}; re-pinned when planned again"
            ),
            Self::Gone { card } => write!(f, "{card}: file gone from main"),
            Self::Newer { card, pin } => write!(
                f,
                "{card}: pinned at {pin}, which main did not hold when fetched; left alone"
            ),
            Self::NoSuchEpoch { epoch } => write!(f, "{epoch}: the API knows no such epoch"),
        }
    }
}

#[derive(Serialize)]
struct Report {
    tip: Oid,
    dry_run: bool,
    found: Vec<Found>,
}

struct Sweep<'a> {
    ctx: &'a Ctx,
    read: Client,
    /// `None` with `--dry-run`.
    plan: Option<Client>,
    /// Given for every card. By default each card's names the commit that changed its file.
    reason: Option<String>,
    root: PathBuf,
    /// The cards folder's path from the root.
    prefix: String,
    /// The files main's tip holds in the cards folder.
    files: BTreeSet<String>,
    report: Report,
}

pub async fn repin_behind(
    ctx: &Ctx,
    cards: Option<PathBuf>,
    reason: Option<String>,
    dry_run: bool,
) -> Result<(), Error> {
    let reason = match reason {
        Some(text) => Some(Reason::given(Flag::Reason, Some(text))?.into_text()),
        None => None,
    };
    let own = ctx.epoch()?;
    let read = with(own, "read")?;
    let plan = match dry_run {
        true => None,
        false => Some(with(own, "plan")?),
    };
    let cards = cards
        .or_else(|| std::env::var_os("CM_CARDS_DIR").map(PathBuf::from))
        .ok_or_else(|| {
            Error::Input(
                "give --cards <folder> or set CM_CARDS_DIR: the folder that holds <epoch>/<card>.md"
                    .to_owned(),
            )
        })?;
    let (root, prefix) = git::folder(&cards)?;
    let tip = git::main_tip(&root)?;
    let files = git::files(&root, &tip, &prefix)?;
    let epochs: BTreeSet<&str> = files
        .iter()
        .filter_map(|path| Some(path.strip_prefix(&prefix)?.split_once('/')?.0))
        .collect();
    // A folder whose name is no id, such as `.github`, names no epoch.
    let epochs: Vec<Id> = epochs.iter().filter_map(|name| name.parse().ok()).collect();
    if epochs.is_empty() {
        return Err(Error::Input(format!(
            "main at {tip} holds no epoch folder in {}: give --cards the folder that holds <epoch>/<card>.md",
            cards.display()
        )));
    }
    let mut sweep = Sweep {
        ctx,
        read,
        plan,
        reason,
        root,
        prefix,
        files,
        report: Report {
            tip,
            dry_run,
            found: Vec::new(),
        },
    };
    let mut swept = Ok(());
    for epoch in &epochs {
        swept = sweep.epoch(epoch).await;
        if swept.is_err() {
            break;
        }
    }
    let report = sweep.report;
    // The plain lines are out already, each as it happened.
    if ctx.json {
        ctx.show(&report, String::new)?;
    }
    swept?;
    let refused: Vec<String> = report
        .found
        .into_iter()
        .filter_map(|found| match found {
            Found::Refused { card, .. } => Some(card),
            _ => None,
        })
        .collect();
    match refused.is_empty() {
        true => Ok(()),
        false => Err(Error::NotRepinned(refused)),
    }
}

impl Sweep<'_> {
    /// Keeps a line, printed now, so a sweep that stops has said what it did.
    fn say(&mut self, found: Found) {
        if !self.ctx.json {
            println!("{found}");
        }
        self.report.found.push(found);
    }

    async fn epoch(&mut self, epoch: &Id) -> Result<(), Error> {
        let board = match call!(self.read, get_board, epoch.as_str(), None) {
            Ok(board) => board,
            Err(error) if no_such_epoch(&error) => {
                self.say(Found::NoSuchEpoch {
                    epoch: epoch.clone(),
                });
                return Ok(());
            }
            Err(why) => {
                return Err(Error::Input(format!("epoch {epoch} can't be read: {why}")));
            }
        };
        // A card made on another card or on a lane has no file of its own.
        for line in board.cards.iter().filter(|line| {
            live(line.state) && line.subject.is_none() && line.subject_lane.is_none()
        }) {
            self.card(epoch, &line.card).await?;
        }
        Ok(())
    }

    async fn card(&mut self, epoch: &Id, id: &str) -> Result<(), Error> {
        let card = format!("{epoch}:{id}");
        let seen = call!(self.read, get_card, epoch.as_str(), id)
            .map_err(|why| Error::Input(format!("{card} can't be read: {why}")))?;
        // The view is newer than the board: the card may have ended since.
        let state = seen.line.state;
        let types::RoleView::WorkView(work) = &seen.detail.role else {
            return Ok(());
        };
        if !live(state) {
            return Ok(());
        }
        let path = format!("{}{epoch}/{id}.md", self.prefix);
        let tip = &self.report.tip;
        let file = match self.files.contains(&path) {
            true => Some(git::revision(&self.root, &path, tip)?),
            false => None,
        };
        if let Some(file) = &file
            && file.hash.eq_ignore_ascii_case(&work.file.hash)
        {
            return Ok(());
        }
        let from = Oid::parse(pinned_at(work)?).map_err(|why| Error::BadReply {
            operation: "get_card",
            why: format!("the file pin {}: {why}", work.file.reference),
        })?;
        if !git::reaches(&self.root, tip, &from)? {
            self.say(Found::Newer { card, pin: from });
            return Ok(());
        }
        let Some(file) = file else {
            self.say(Found::Gone { card });
            return Ok(());
        };
        if state != StateWord::Planned {
            self.say(Found::Started { card, state });
            return Ok(());
        }
        let changed = git::last_change(&self.root, tip, &path)?;
        let to = tip.clone();
        if let Some(plan) = &self.plan {
            let body = types::RepinBody {
                file,
                from: from.to_string(),
                reason: match &self.reason {
                    Some(reason) => reason.clone(),
                    None => format!("its file changed on main at {changed}"),
                },
            };
            match call!(plan, repin_card, epoch.as_str(), id, &body) {
                Ok(_) => {}
                Err(refused @ (Error::Refused(_) | Error::Token(_))) => {
                    self.say(Found::Refused {
                        card,
                        why: refused.to_string(),
                    });
                    return Ok(());
                }
                Err(why) => {
                    return Err(Error::Input(format!(
                        "stopped at {card}, which may have been re-pinned; run it again to finish: {why}"
                    )));
                }
            }
        }
        self.say(Found::Repinned {
            card,
            from,
            to,
            changed,
        });
        Ok(())
    }
}

fn live(state: StateWord) -> bool {
    match state {
        StateWord::Planned | StateWord::Working | StateWord::Submitted => true,
        StateWord::Shipped | StateWord::Cancelled => false,
    }
}
