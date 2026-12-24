//! `cm epoch preview`: the packets a lane table on disk would hand out, before it is published.

use std::path::Path;

use super::{call, with};
use crate::Ctx;
use crate::api::{
    self,
    types::{DraftBody, PreviewBody, Previewed},
};
use crate::error::Error;
use crate::git;
use crate::id::Id;

/// Reads the table, every recipe file it names and the card's file from the disk, and prints
/// each claim the API answers with. Every file that can't be read is named, and then nothing
/// is sent. A recipe file is read only from inside the table's checkout.
pub async fn preview(ctx: &Ctx, table: &Path, lane: &Id, file: &Path) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let card = crate::stem(file, None)?;
    let (root, path) = git::locate(table)?;
    let text = git::on_disk(&root, &path)?.text;
    let lanes = crate::lanes::parse(&text, &table.display().to_string())?;
    let mut unread = Vec::new();
    let mut drafts = Vec::new();
    for recipe in lanes.recipes {
        match git::named_on_disk(&root, &recipe.path) {
            Ok(file) => drafts.push(DraftBody {
                file,
                id: recipe.id,
                kind: recipe.kind,
            }),
            Err(why) => unread.push(format!("{}/{}: {why}", recipe.kind, recipe.id)),
        }
    }
    let file = match git::locate(file).and_then(|(root, path)| git::on_disk(&root, &path)) {
        Ok(file) if unread.is_empty() => file,
        read => {
            unread.extend(read.err().map(|why| format!("the card: {why}")));
            return Err(Error::Input(format!(
                "{}\nNothing was sent",
                unread.join("\n")
            )));
        }
    };
    let body = PreviewBody {
        drafts,
        file,
        lane: lane.to_string(),
        lanes: lanes.body.lanes,
    };
    let preview = call!(
        with(epoch, "read")?,
        preview_packets,
        epoch.as_str(),
        card.as_str(),
        &body
    )?;
    ctx.show(&preview, || {
        let row = |claim: &Previewed| {
            let size = match &claim.packet {
                Some(packet) => format!("{} bytes", packet.len()),
                None => "no packet".to_owned(),
            };
            format!("{} {} {} {size}", claim.lane, claim.card, claim.card_kind)
        };
        let rows: Vec<String> = preview.claims.iter().map(row).collect();
        rows.join("\n")
    })
}
