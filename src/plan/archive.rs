//! An archive mark changes visibility, never the state used to decide whether work can start.

use super::{call, with};
use crate::api::{self, types};
use crate::id::Id;
use crate::reason::{Flag, Reason};
use crate::{Ctx, Error, tokens};

fn names(cards: Vec<Id>) -> Result<Vec<String>, Error> {
    if cards.len() > 500 {
        return Err(Error::Input(format!(
            "got {} card names. Give at most 500 per command",
            cards.len()
        )));
    }
    Ok(cards.into_iter().map(String::from).collect())
}

pub async fn archive(
    ctx: &Ctx,
    cards: Vec<Id>,
    age: Option<i64>,
    reason: String,
) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    // A slow batch must not bring newer endings into this sweep.
    let ended_before = age
        .map(|seconds| {
            // A future cutoff would select every eligible card.
            if seconds < 0 {
                return Err(Error::Input(
                    "give a nonnegative age such as --ended-before 7d".into(),
                ));
            }
            tokens::now().checked_sub_signed(seconds).ok_or_else(|| {
                Error::Input("--ended-before is before 1970. Give a shorter duration".into())
            })
        })
        .transpose()?;
    let body = types::ArchiveBody {
        cards: names(cards)?,
        ended_before,
        reason: Reason::given(Flag::Reason, Some(reason))?.into_text(),
    };
    let mut changes = Changes::default();
    loop {
        let reply = batch(epoch, &body).await.inspect_err(|_| {
            if ended_before.is_some() {
                eprintln!(
                    "{} confirmed archived. Run the same command again to finish the rest.",
                    changes.count
                );
            }
        })?;
        changes.record(ctx, reply.cards);
        if ended_before.is_none() || reply.left.unwrap_or_default() == 0 {
            return changes.show(ctx, "archived");
        }
    }
}

async fn batch(epoch: &Id, body: &types::ArchiveBody) -> Result<types::ArchiveReply, Error> {
    let reply = call!(with(epoch, "plan")?, archive_cards, epoch.as_str(), body)?;
    if reply.cards.is_empty() && reply.left.is_some_and(|n| n > 0) {
        return Err(Error::BadReply {
            operation: "archive_cards",
            why: "no cards changed but more are left".into(),
        });
    }
    Ok(reply)
}

pub async fn unarchive(ctx: &Ctx, cards: Vec<Id>, reason: String) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let body = types::UnarchiveBody {
        cards: names(cards)?,
        reason: Reason::given(Flag::Reason, Some(reason))?.into_text(),
    };
    let reply = call!(with(epoch, "plan")?, unarchive_cards, epoch.as_str(), &body)?;
    let mut changes = Changes::default();
    changes.record(ctx, reply.cards);
    changes.show(ctx, "unarchived")
}

/// Print confirmed names as each batch arrives. Only JSON needs them all at once.
#[derive(Default, serde::Serialize)]
struct Changes {
    cards: Vec<String>,
    count: usize,
}

impl Changes {
    fn record(&mut self, ctx: &Ctx, cards: Vec<String>) {
        self.count += cards.len();
        if ctx.json {
            self.cards.extend(cards);
        } else {
            for card in cards {
                println!("{card}");
            }
        }
    }

    fn show(&self, ctx: &Ctx, verb: &str) -> Result<(), Error> {
        ctx.show(self, || format!("{} {verb}", self.count))
    }
}

pub(super) fn state(word: impl std::fmt::Display, archived: bool) -> String {
    if archived {
        format!("archived ({word})")
    } else {
        word.to_string()
    }
}

pub(super) async fn ended(epoch: &Id, all: bool) -> Result<types::Ended, Error> {
    let mut cards = Vec::new();
    let left_out = read_ended(&with(epoch, "read")?, epoch, |page| {
        cards.extend(page);
        all
    })
    .await?;
    Ok(types::Ended { cards, left_out })
}

/// One page of endings and the cursor for the next page, if any.
pub(crate) async fn ended_page(
    read: &api::Client,
    epoch: &Id,
    after: Option<&str>,
) -> Result<(types::Ended, Option<String>), Error> {
    let page = call!(read, get_ended, epoch.as_str(), after)?;
    if page.left_out == 0 {
        return Ok((page, None));
    }
    let next = page.cards.last().map(|c| c.card.clone());
    if next.is_none() || next.as_deref() == after {
        return Err(Error::BadReply {
            operation: "get_ended",
            why: "more cards but no new name for the next page".into(),
        });
    }
    Ok((page, next))
}

/// Visit a page at a time until the caller has the endings it needs.
pub(super) async fn read_ended(
    read: &api::Client,
    epoch: &Id,
    mut more: impl FnMut(Vec<types::EndedCard>) -> bool,
) -> Result<u64, Error> {
    let mut after = None;
    loop {
        let (page, next) = ended_page(read, epoch, after.as_deref()).await?;
        if !more(page.cards) || next.is_none() {
            return Ok(page.left_out);
        }
        after = next;
    }
}

pub(super) fn append(mut text: String, ended: &types::Ended) -> String {
    text.push_str("\nFinished cards:");
    for card in &ended.cards {
        let state = state(card.state, card.archived_at.is_some());
        let at = card.ended_at.map_or_else(|| "-".into(), crate::line::utc);
        text.push_str(&format!("\n{} {} {state} {at}", card.card, card.lane));
        if let Some(word) = card.promise {
            text.push_str(&format!(" kind={word}"));
        }
        if let Some(title) = &card.title {
            text.push(' ');
            text.push_str(title);
        }
    }
    if ended.left_out > 0 {
        text.push_str(&format!(
            "\n{} more. Run cm board --archived --all to see them.",
            ended.left_out
        ));
    }
    text
}
