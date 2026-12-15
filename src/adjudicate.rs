//! What an adjudicator works a decision through: the yields waiting on one, a yield's
//! enabled moves, the packet it decides on, a lane's claim order, and the move it takes with
//! its why. Reads use the `read` token; a move uses the epoch's `adjudicate` token.

pub(crate) mod why;

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::id::Id;
use crate::plan::{call, view, with};

pub use why::Checkout;

pub async fn yields(ctx: &Ctx) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let listed = call!(with(epoch, "read")?, list_yields, epoch.as_str())?;
    ctx.show(&listed, || {
        let rows: Vec<String> = listed
            .yields
            .iter()
            .map(|y| {
                let on = match (&y.subject, &y.subject_lane) {
                    (Some(card), _) => format!(" on {card}"),
                    (None, Some(lane)) => format!(" on lane {lane}"),
                    (None, None) => String::new(),
                };
                let opened = match (y.opened, y.age) {
                    (Some(seq), Some(age)) => format!(", opened at {seq}, {age}s ago"),
                    (Some(seq), None) => format!(", opened at {seq}"),
                    (None, _) => ", its opening write no longer kept".to_owned(),
                };
                format!("{} {} ({}){on}{opened}", y.card, y.kind, y.lane)
            })
            .collect();
        match rows.is_empty() {
            true => "no yields".to_owned(),
            false => rows.join("\n"),
        }
    })
}

pub async fn moves(ctx: &Ctx, card: &Id) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let listed = call!(
        with(epoch, "read")?,
        list_moves,
        epoch.as_str(),
        card.as_str()
    )?;
    ctx.show(&listed, || {
        let with_dependents = |dependents: Option<types::DependentsWord>| match dependents {
            Some(d) => format!(" (dependents {d})"),
            None => String::new(),
        };
        let mut rows = vec![format!("{} {}", listed.card, listed.kind)];
        rows.extend(listed.moves.iter().map(|m| {
            format!(
                "move {}{}: {} {}",
                m.move_,
                with_dependents(m.dependents),
                m.step,
                m.card
            )
        }));
        rows.extend(listed.refused.iter().map(|m| {
            format!(
                "refused {}{}: {} {}: {}",
                m.move_,
                with_dependents(m.dependents),
                m.step,
                m.card,
                m.code
            )
        }));
        rows.join("\n")
    })
}

pub async fn queue(ctx: &Ctx, lane: &Id) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let queue = call!(
        with(epoch, "read")?,
        get_queue,
        epoch.as_str(),
        lane.as_str()
    )?;
    ctx.show(&queue, || {
        let mut rows = vec![format!("{}: {} cards", queue.lane, queue.cards.len())];
        rows.extend(queue.cards.iter().map(|line| {
            let held = match (&line.hold, line.claimable) {
                (_, true) => "claimable".to_owned(),
                (Some(hold), false) => format!("held: {}", hold_text(hold)),
                (None, false) => "held".to_owned(),
            };
            format!(
                "{} {} {}/{} {held}",
                line.position, line.card, line.seat.band, line.seat.position
            )
        }));
        rows.join("\n")
    })
}

fn hold_text(hold: &types::HoldView) -> String {
    use types::HoldView as H;
    match hold {
        H::LeasedHold(_) => "leased".to_owned(),
        H::SubmittedHold(_) => "submitted".to_owned(),
        H::PausedHold(h) => format!("paused by {}", h.bugs.join(" ")),
        H::WaitsHold(h) => format!("waits on {}", h.cards.join(" ")),
        H::CappedHold(h) => format!("capped on {}", h.counter),
        H::PreflightHold(_) => "preflight".to_owned(),
        H::LastAttemptHold(_) => "last_attempt".to_owned(),
        H::FullHold(_) => "full".to_owned(),
    }
}

/// A packet built from what the store keeps of a card: the card's view, the view of the
/// card it is filed on, and the views of the cards their histories name: the gates, whose
/// views hold the verdicts, and any other card a write opened. `text` is what
/// is shown; `hash` is its SHA-256.
#[derive(Serialize)]
pub struct Built {
    card: String,
    hash: String,
    packet: String,
    #[serde(rename = "yield")]
    seen: types::CardView,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<types::CardView>,
    named: Vec<types::CardView>,
}

fn card_id(name: &str) -> Result<Id, Error> {
    name.parse().map_err(|why| Error::BadReply {
        operation: "get_card",
        why: format!("the card {name:?}: {why}"),
    })
}

/// The cards the histories name that were not read yet: each card a write opened, and each
/// gate a verdict judged. A card's view holds only the writes whose receipts name it, and a
/// verdict's receipt names its gate, so a work card's verdicts are read from its gates.
fn named(views: &[&types::CardView]) -> Vec<String> {
    let mut cards: Vec<String> = Vec::new();
    let read: Vec<&str> = views.iter().map(|v| v.line.card.as_str()).collect();
    for logged in views.iter().flat_map(|v| &v.history) {
        let judged = match &logged.receipt {
            Some(types::Receipt::Judged(judged)) => Some(&judged.card),
            _ => None,
        };
        for card in logged.opened.iter().chain(judged) {
            if !read.contains(&card.as_str()) && !cards.contains(card) {
                cards.push(card.clone());
            }
        }
    }
    cards
}

/// The card's packet as cm builds it, for a yield with no claim packet: its text (a bug
/// card's reason and filing), its history, the card it is filed on with its history, every
/// verdict's findings and every submission's revision in those histories and in the cards
/// they name, and the file revisions that card is pinned to. Every value is rendered as
/// the document gives it.
pub async fn build(epoch: &Id, card: &Id) -> Result<Built, Error> {
    let seen = view(epoch, card).await?;
    let subject = match &seen.line.subject {
        Some(subject) => Some(view(epoch, &card_id(subject)?).await?),
        None => None,
    };
    let mut read = Vec::new();
    for other in named(&std::iter::once(&seen).chain(&subject).collect::<Vec<_>>()) {
        read.push(view(epoch, &card_id(&other)?).await?);
    }
    let packet = render(epoch, &seen, subject.as_ref(), &read)?;
    Ok(Built {
        card: seen.line.card.clone(),
        hash: crate::git::sha256(packet.as_bytes()),
        packet,
        seen,
        subject,
        named: read,
    })
}

fn json(value: &impl Serialize) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|e| Error::Input(e.to_string()))
}

fn render(
    epoch: &Id,
    seen: &types::CardView,
    subject: Option<&types::CardView>,
    named: &[types::CardView],
) -> Result<String, Error> {
    let mut text = format!(
        "# Packet of {}, read in epoch {epoch}, lineage {}\n\n## The card\n\n{}\n",
        seen.line.card,
        seen.lineage,
        json(&seen.line)?
    );
    if let types::RoleView::BugView(bug) = &seen.detail.role {
        text.push_str(&format!("\nFiled for {}", bug.why));
        if let Some(filed) = &bug.filed {
            text.push_str(&format!(", by {}", json(filed)?));
        }
        text.push_str(".\n\n### Its text\n\n");
        match &bug.reason {
            Some(reason) => text.push_str(&format!("{reason}\n")),
            None => text.push_str("(no reason recorded)\n"),
        }
    }
    text.push_str(&format!(
        "\n### Its standing\n\n{}\n\n### Its history\n\n",
        json(&seen.detail)?
    ));
    history(&mut text, &seen.history)?;
    if let Some(subject) = subject {
        text.push_str(&format!(
            "\n## The card it is filed on\n\n{}\n\n### Its standing\n\n{}\n\n### Its history\n\n",
            json(&subject.line)?,
            json(&subject.detail)?
        ));
        history(&mut text, &subject.history)?;
    }
    text.push_str("\n## The cards their histories name\n\n");
    if named.is_empty() {
        text.push_str("(none)\n");
    }
    for other in named {
        text.push_str(&format!("{}\n", json(&other.line)?));
    }
    // A write a card's view and its gate's both hold is shown once, in the order written.
    let mut histories: Vec<&types::Logged> = std::iter::once(seen)
        .chain(subject)
        .chain(named)
        .flat_map(|v| &v.history)
        .collect();
    histories.sort_by_key(|logged| logged.seq);
    histories.dedup_by_key(|logged| logged.seq);
    let (mut findings, mut revisions) = (Vec::new(), Vec::new());
    for logged in histories {
        match &logged.event {
            Some(types::EventView::VerdictView(v)) => {
                findings.push(format!(
                    "- event {}: {} generation {} {}",
                    logged.seq, v.card, v.generation, v.verdict
                ));
                for finding in &v.findings {
                    findings.push(format!("  - {}", json(finding)?));
                }
            }
            Some(types::EventView::SubmitView(s)) => revisions.push(format!(
                "- event {}: {} generation {}: {} adopts {}",
                logged.seq,
                s.card,
                s.generation,
                json(&s.revision)?,
                json(&s.adopts)?
            )),
            _ => {}
        }
    }
    if let Some(types::RoleView::WorkView(work)) = subject.map(|s| &s.detail.role) {
        revisions.push(format!(
            "- its file {}, relies on {}",
            json(&work.file)?,
            json(&work.relies_on)?
        ));
    }
    for (title, lines) in [("Findings", findings), ("Revisions", revisions)] {
        text.push_str(&format!("\n## {title}\n\n"));
        match lines.is_empty() {
            true => text.push_str("(none)\n"),
            false => text.push_str(&format!("{}\n", lines.join("\n"))),
        }
    }
    Ok(text)
}

fn history(text: &mut String, history: &[types::Logged]) -> Result<(), Error> {
    if history.is_empty() {
        text.push_str("(none kept)\n");
    }
    for logged in history {
        text.push_str(&format!("{}\n", json(logged)?));
    }
    Ok(())
}

/// `cm packet --card X` with no generation: the built packet, its text followed by a last
/// line with the text's SHA-256.
pub async fn packet(ctx: &Ctx, card: &Id) -> Result<(), Error> {
    let built = build(ctx.epoch()?, card).await?;
    ctx.show(&built, || format!("{}sha256 {}", built.packet, built.hash))
}

/// What a move is given beside its card.
#[derive(clap::Args)]
pub struct WhyArgs {
    /// The why: a TOML document as `take_move` documents it. cm adds `move` when it is
    /// missing and a `[provenance]` table, which the file must not have.
    #[arg(long, value_name = "FILE")]
    why_file: PathBuf,
    /// The local checkout of a repository the why cites, as `<owner>/<name>=<folder>`.
    /// Without one, a citation naming a repository resolves in the current folder's checkout
    /// when its `origin` is that repository, and one naming none resolves there.
    #[arg(long, value_name = "REPO=FOLDER")]
    checkout: Vec<Checkout>,
    /// The SHA-256 of the packet decided on, the last line `cm packet --card` printed. cm
    /// builds the packet again and sends nothing when it differs.
    #[arg(long, value_name = "SHA256")]
    packet_sha256: String,
}

/// `decide` and `escalate`: the why is checked here first, every commit and line it cites
/// resolved, and nothing is sent when one does not; then the packet is built again, nothing
/// sent when its hash is not the one read, the provenance added, and the move sent with the
/// `adjudicate` token.
pub async fn take(ctx: &Ctx, card: &Id, word: types::MoveWord, args: WhyArgs) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let text = std::fs::read_to_string(&args.why_file).map_err(|e| Error::io(&args.why_file, e))?;
    let here = std::env::current_dir().map_err(|e| Error::io(Path::new("."), e))?;
    let checked = why::check(&text, word, &here, &args.checkout)?;
    let built = build(epoch, card).await?;
    if !built.hash.eq_ignore_ascii_case(&args.packet_sha256) {
        return Err(Error::Why(vec![why::Problem::PacketChanged {
            read: args.packet_sha256,
            now: built.hash,
        }]));
    }
    let body = types::MoveBody {
        why: checked.with_provenance(&built.hash)?,
    };
    let written = api::patiently(|| {
        let client = with(epoch, "adjudicate")?;
        let (epoch, card, body) = (epoch.clone(), card.clone(), body.clone());
        Ok(async move { call!(client, take_move, epoch.as_str(), card.as_str(), &body) })
    })
    .await?;
    ctx.answer(&written)
}
