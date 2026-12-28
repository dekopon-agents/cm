//! Saved generations. Only the API can rebuild one from its original events and pins.

use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::path::Path;

use super::{Ctx, Error, Id, api, call, types, with};
use types::{PacketReplacement, Problem, ProblemPlainCode, RebuildBody};

pub async fn packet(
    ctx: &Ctx,
    card: &Id,
    generation: u64,
    holder: Option<(Id, String)>,
    files: &[String],
) -> Result<(), Error> {
    let body = replacements(files)?;
    let epoch = ctx.epoch()?;
    let (client, claim) = match &holder {
        Some((lane, claim)) => (with(epoch, lane.as_str())?, Some(claim.as_str())),
        None => (with(epoch, "read")?, None),
    };
    let (epoch, card) = (epoch.as_str(), card.as_str());
    let Some(body) = body else {
        let saved = call!(client, get_packet, epoch, card, generation, claim)?;
        return show(ctx, &saved, saved.packet.as_deref());
    };

    let rebuilt = call!(
        client,
        rebuild_packet,
        epoch,
        card,
        generation,
        claim,
        &body
    )
    .map_err(rebuild_error)?;
    let text = rebuilt.packet.as_deref().ok_or_else(|| Error::BadReply {
        operation: "rebuild_packet",
        why: "missing packet text. Omit --with to read the saved generation".to_owned(),
    })?;
    show(ctx, &rebuilt, Some(text))
}

fn rebuild_error(mut error: Error) -> Error {
    if let Error::Refused(Problem::Plain(problem)) = &mut error {
        match problem.code {
            ProblemPlainCode::NoPath => problem.sentence.push_str(
                "\nThis API is too old for cm packet --with. Upgrade the API or omit --with.",
            ),
            ProblemPlainCode::HistoryUnavailable
            | ProblemPlainCode::Unregistered
            | ProblemPlainCode::OtherPacket => problem
                .sentence
                .push_str("\nOmit --with to read the saved packet."),
            _ => {}
        }
    }
    error
}

/// The plain form is the API's text, with no line ending added.
fn show(ctx: &Ctx, reply: &impl serde::Serialize, text: Option<&str>) -> Result<(), Error> {
    if let (false, Some(text)) = (ctx.json, text) {
        return write_text(text);
    }
    ctx.show(reply, || "(no packet: the lane has no recipe)".to_owned())
}

pub(super) fn write_text(text: &str) -> Result<(), Error> {
    let mut out = std::io::stdout().lock();
    out.write_all(text.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|e| Error::io(Path::new("<stdout>"), e))
}

fn replacements(files: &[String]) -> Result<Option<RebuildBody>, Error> {
    if files.is_empty() {
        return Ok(None);
    }
    // Bound the file reads together, then count the JSON envelope and escaping too.
    const LIMIT: usize = 1024 * 1024;
    const TOO_LARGE: &str = "reduce the --with request to at most 1 MiB including JSON";
    let mut remaining = LIMIT;
    let mut names = BTreeSet::new();
    let mut replacements = Vec::new();
    let mut problems = Vec::new();
    for arg in files {
        let (kind, id, path) = match crate::lanes::recipe_file(arg) {
            Ok(file) => file,
            Err(why) => {
                problems.push(format!("--with {arg}: {why}"));
                continue;
            }
        };
        if !names.insert((kind, id.as_str().to_ascii_lowercase())) {
            problems.push(format!("--with {arg}: give each name only once"));
        }
        let mut text = String::new();
        match std::fs::File::open(path)
            .and_then(|file| file.take(remaining as u64 + 1).read_to_string(&mut text))
        {
            Ok(n) if n > remaining => problems.push(format!("--with {arg}: {TOO_LARGE}")),
            Ok(n) => {
                remaining -= n;
                replacements.push(PacketReplacement {
                    kind,
                    id: id.into(),
                    text,
                });
            }
            Err(why) => problems.push(format!("--with {arg}: {why}")),
        }
    }
    if !problems.is_empty() {
        return Err(Error::Input(problems.join("\n")));
    }
    let body = RebuildBody { replacements };
    let encoded = serde_json::to_vec(&body).map_err(|e| Error::Input(e.to_string()))?;
    if encoded.len() > LIMIT {
        return Err(Error::Input(TOO_LARGE.to_owned()));
    }
    Ok(Some(body))
}
