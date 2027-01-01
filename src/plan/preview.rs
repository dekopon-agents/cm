//! Read-only previews from a table on disk or a single accepted rule.

use std::path::Path;

use super::{call, with};
use crate::Ctx;
use crate::api::{
    self,
    types::{
        CardKind, DraftBody, FileBody, KitRow, LaneHead, LaneRowModelLane, LaneRowModelLaneWorker,
        LaneRowPersonLane, LaneRowPersonLaneWorker, LimitsRow, Preview, PreviewBody, Previewed,
        RecipeKind, RecipeRow,
    },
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
    let preview = packets(epoch, card.as_str(), &body).await?;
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

async fn packets(epoch: &Id, card: &str, body: &PreviewBody) -> Result<Preview, Error> {
    call!(
        with(epoch, "read")?,
        preview_packets,
        epoch.as_str(),
        card,
        body
    )
}

const HELPER: &str = "helper";

/// A preview needs a 40-digit revision even for text that has never been on disk.
fn draft(path: String, text: String) -> FileBody {
    let hash = git::sha256(text.as_bytes());
    FileBody {
        commit: hash[..40].to_owned(),
        hash,
        path,
        text,
    }
}

/// Draft only the template so the preview uses the accepted worker rule.
fn helper_preview(epoch: &Id) -> PreviewBody {
    let head = |name: &str| LaneHead {
        name: name.into(),
        // A cap of one skips the preview's simulated ask.
        asks: 1,
        preflight: None,
        after: vec![],
        adopts: false,
        conflicts: None,
        direct: None,
        merge_fixes: None,
        replacements: None,
        repos: vec![],
        rounds: None,
    };
    let person = |name| LaneRowPersonLane {
        worker: LaneRowPersonLaneWorker::Person,
        lane: head(name),
        kit: None,
    };
    let lane = LaneRowModelLane {
        worker: LaneRowModelLaneWorker::Model,
        lane: head(HELPER),
        limits: LimitsRow {
            capacity: 1,
            lease: 3600,
            attempts: 1,
            waiting: None,
        },
        kit: KitRow {
            harness: "codex-exec".into(),
            model: "preview".into(),
            effort: "low".into(),
            also: vec![],
            recipe: RecipeRow {
                template: HELPER.into(),
                rules: vec!["worker".into()],
                skills: vec![],
            },
        },
    };
    let card = format!(
        "+++\nname = 'cmrn:{epoch}:card/{HELPER}'\ntitle = 'Preview'\nclasses = ['change']\n\
         repo = 'demo/tools'\nrelies_on = []\n+++\nPreview the preamble.\n"
    );
    PreviewBody {
        lane: HELPER.into(),
        lanes: vec![
            lane.into(),
            person(crate::lanes::DISPUTES).into(),
            person("mac").into(),
        ],
        file: draft(format!("cards/{epoch}/{HELPER}.md"), card),
        drafts: vec![DraftBody {
            kind: RecipeKind::Template,
            id: HELPER.into(),
            file: draft(
                format!("templates/{HELPER}.md"),
                "{{rules}}\n{{card}}\n{{lease}}\n".into(),
            ),
        }],
    }
}

/// Strip one quote marker and at most one space per line, including quoted blank lines.
fn preamble(packet: &str) -> Result<String, Error> {
    let mut lines = packet.lines().skip_while(|line| !line.starts_with('>'));
    let text = lines
        .by_ref()
        .map_while(|line| line.strip_prefix('>'))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() || lines.any(|line| line.starts_with('>')) {
        return Err(Error::Input(
            "preamble unavailable. Give the accepted worker rule one nonempty quote block".into(),
        ));
    }
    Ok(text)
}

pub async fn subagent(ctx: &Ctx, claude: bool) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let preview = packets(epoch, HELPER, &helper_preview(epoch)).await?;
    let packet = preview
        .claims
        .iter()
        .find(|c| c.card_kind == CardKind::Work && c.card == HELPER && c.lane == HELPER)
        .and_then(|c| c.packet.as_deref())
        .ok_or_else(|| {
            Error::Input(
                "preamble unavailable. Check that the preview returned a work packet".into(),
            )
        })?;
    let prompt = preamble(packet)?;
    let output = if claude {
        serde_json::json!({(HELPER): {
            "description": "General-purpose helper for delegated tasks.",
            "prompt": prompt,
        }})
        .to_string()
    } else if ctx.json {
        serde_json::Value::String(prompt).to_string()
    } else {
        prompt
    };
    super::packet::write_text(&output)
}
