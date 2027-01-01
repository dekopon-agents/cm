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

pub(crate) async fn lane_queue(epoch: &Id, lane: &str) -> Result<types::LaneQueue, Error> {
    call!(with(epoch, "read")?, get_queue, epoch.as_str(), lane)
}

pub async fn queue(ctx: &Ctx, lane: &Id) -> Result<(), Error> {
    let queue = lane_queue(ctx.epoch()?, lane.as_str()).await?;
    ctx.show(&queue, || {
        let mut rows = vec![format!("{}: {} cards", queue.lane, queue.cards.len())];
        rows.extend(queue.cards.iter().map(|line| {
            let held = match (&line.hold, line.claimable) {
                (_, true) => "claimable".to_owned(),
                (Some(hold), false) => held_text(hold, &line.outside),
                (None, false) => "held".to_owned(),
            };
            format!(
                "{} {} {}/{} {held}{}",
                line.position,
                line.card,
                line.seat.band,
                line.seat.position,
                parking(&line.outside)
            )
        }));
        rows.join("\n")
    })
}

pub(crate) fn release_wait_text(wait: &types::Outside) -> Option<String> {
    let (row, action) = match (&wait.released, &wait.live) {
        (Some(row), _) => (row, "be released"),
        (_, Some(row)) => (row, "go live"),
        _ => return None,
    };
    let version = wait
        .version
        .as_ref()
        .map_or(String::new(), |v| format!(" {v}"));
    Some(format!("waits for {row}{version} to {action}"))
}

pub(crate) fn park_text(wait: &types::Outside) -> Option<String> {
    let actor = wait.parked.as_ref()?;
    let mut text = format!("parked by {actor}");
    if let Some(note) = &wait.note {
        text.push_str(&format!(": {}", crate::reason::one_line(note)));
    }
    Some(text)
}

/// A park is visible even when the queue names a different hold first.
pub(crate) fn parking(outside: &[types::Outside]) -> String {
    let mut text = String::new();
    for park in outside.iter().filter_map(park_text) {
        text.push_str(", ");
        text.push_str(&park);
    }
    text
}

pub(crate) fn dates(outside: &[types::Outside]) -> impl Iterator<Item = (&str, bool)> {
    outside
        .iter()
        .filter_map(|wait| Some((wait.after.as_deref()?, wait.met)))
}

pub(crate) fn unmet_dates(outside: &[types::Outside]) -> impl Iterator<Item = &str> {
    dates(outside).filter_map(|(after, met)| (!met).then_some(after))
}

pub(crate) fn held_text(hold: &types::HoldView, outside: &[types::Outside]) -> String {
    use types::HoldView as H;
    let reason = match hold {
        H::LeasedHold(_) => "leased".to_owned(),
        H::SubmittedHold(_) => "submitted".to_owned(),
        H::PausedHold(h) => format!("paused by {}", h.bugs.join(" ")),
        H::WaitsHold(h) => format!("waits on {}", h.cards.join(" ")),
        H::OutsideHold(_) if unmet_dates(outside).next().is_some() => {
            "waiting for a date".to_owned()
        }
        H::OutsideHold(_) => return "held".to_owned(),
        H::CappedHold(h) => format!("capped on {}", h.counter),
        H::PreflightHold(_) => "preflight".to_owned(),
        H::LastAttemptHold(_) => "last_attempt".to_owned(),
        H::FullHold(_) => "full".to_owned(),
    };
    format!("held: {reason}")
}

/// A packet built from what the store keeps of a card: the card's view, the views up its
/// subject chain (the card it is filed on, the card that one is filed on, and so on), and the
/// views of every card a history read names, until none names a card not read: the gates,
/// whose views hold the verdicts, and any other card a write opened. `text` is what is shown;
/// `hash` is its SHA-256.
#[derive(Serialize)]
pub struct Built {
    card: String,
    pub(crate) hash: String,
    pub(crate) packet: String,
    #[serde(rename = "yield")]
    pub(crate) seen: types::CardView,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<types::CardView>,
    /// The subject's subject, that card's subject, and so on.
    above: Vec<types::CardView>,
    named: Vec<types::CardView>,
}

impl Built {
    /// File revisions carried in the standing of the yield and its subject chain.
    pub(crate) fn pins(&self) -> Vec<types::Pin> {
        let mut pins = Vec::new();
        for view in std::iter::once(&self.seen)
            .chain(&self.subject)
            .chain(&self.above)
        {
            if let types::RoleView::WorkView(work) = &view.detail.role {
                pins.push(work.file.clone());
                pins.extend_from_slice(&work.relies_on);
                pins.extend(work.carded_from.clone());
            }
        }
        pins
    }
}

pub(crate) fn card_id(name: &str) -> Result<Id, Error> {
    name.parse().map_err(|why| Error::BadReply {
        operation: "get_card",
        why: format!("the card {name:?}: {why}"),
    })
}

/// A card of the packet, read once: a card the API does not serve fails the packet, named.
async fn read(epoch: &Id, name: &str, asked: &mut Vec<String>) -> Result<types::CardView, Error> {
    asked.push(name.to_owned());
    view(epoch, &card_id(name)?)
        .await
        .map_err(|why| Error::PacketCard {
            card: name.to_owned(),
            why: Box::new(why),
        })
}

/// The cards the histories name that were not asked for yet: each card a write opened, and
/// each gate a verdict judged. A card's view holds only the writes whose receipts name it
/// and the writes that opened it, so a work card's verdicts are read from its gates, and a
/// gate another gate's verdict opened is named only in that gate's history.
pub(crate) fn named(views: &[&types::CardView], asked: &[String]) -> Vec<String> {
    let mut cards: Vec<String> = Vec::new();
    for logged in views.iter().flat_map(|v| &v.history) {
        let judged = match &logged.receipt {
            Some(types::Receipt::Judged(judged)) => Some(&judged.card),
            _ => None,
        };
        for card in logged.opened.iter().chain(judged) {
            if !asked.contains(card) && !cards.contains(card) {
                cards.push(card.clone());
            }
        }
    }
    cards
}

/// The card's packet as cm builds it, for a yield with no claim packet: its text (a bug
/// card's reason and filing), its history, each card up its subject chain with its history,
/// every verdict's findings and every submission's revision in those histories and in the
/// cards they name, read until none names a card not read, and the file revisions the work
/// card in the chain is pinned to. Every value is rendered as the document gives it.
pub async fn build(epoch: &Id, card: &Id) -> Result<Built, Error> {
    let mut asked = Vec::new();
    let seen = read(epoch, card.as_str(), &mut asked).await?;
    let mut chain = Vec::new();
    let mut up = seen.line.subject.clone();
    while let Some(subject) = up.take().filter(|s| !asked.contains(s)) {
        let filed_on = read(epoch, &subject, &mut asked).await?;
        up = filed_on.line.subject.clone();
        chain.push(filed_on);
    }
    let mut read_named = Vec::new();
    loop {
        let views: Vec<_> = std::iter::once(&seen)
            .chain(&chain)
            .chain(&read_named)
            .collect();
        let more = named(&views, &asked);
        if more.is_empty() {
            break;
        }
        for other in more {
            read_named.push(read(epoch, &other, &mut asked).await?);
        }
    }
    let packet = render(epoch, &seen, &chain, &read_named)?;
    let mut chain = chain.into_iter();
    Ok(Built {
        card: seen.line.card.clone(),
        hash: crate::git::sha256(packet.as_bytes()),
        packet,
        seen,
        subject: chain.next(),
        above: chain.collect(),
        named: read_named,
    })
}

fn json(value: &impl Serialize) -> Result<String, Error> {
    serde_json::to_string(value).map_err(|e| Error::Input(e.to_string()))
}

fn render(
    epoch: &Id,
    seen: &types::CardView,
    chain: &[types::CardView],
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
    let mut below = None;
    for subject in chain {
        let heading = match below {
            None => "The card it is filed on".to_owned(),
            Some(card) => format!("The card {card} is filed on"),
        };
        text.push_str(&format!(
            "\n## {heading}\n\n{}\n\n### Its standing\n\n{}\n\n### Its history\n\n",
            json(&subject.line)?,
            json(&subject.detail)?
        ));
        history(&mut text, &subject.history)?;
        below = Some(&subject.line.card);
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
        .chain(chain)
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
    let work = chain.iter().find_map(|c| match &c.detail.role {
        types::RoleView::WorkView(work) => Some(work),
        _ => None,
    });
    if let Some(work) = work {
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

#[derive(clap::Args, Default)]
pub struct ReplacementArgs {
    /// The new card's file. Its name without the extension is the new id.
    #[arg(long, value_name = "PATH")]
    file: Option<PathBuf>,
    /// Read the file at this commit, which origin/main must hold.
    #[arg(long, value_name = "COMMIT")]
    at: Option<String>,
    /// The new card's lane.
    #[arg(long, value_name = "LANE")]
    on: Option<Id>,
}

/// Check the move's arguments before any read. A replacement must be published before
/// counting the line, and pass the count before the usual why and packet checks.
pub async fn take(
    ctx: &Ctx,
    card: &Id,
    word: types::MoveWord,
    replacement: ReplacementArgs,
    args: WhyArgs,
) -> Result<(), Error> {
    use types::MoveWord::{Drop, Escalate, Replace, Resume};
    let child = match (word, replacement.file, replacement.at, replacement.on) {
        (Replace, Some(path), Some(at), Some(lane)) => {
            let file = crate::git::registered(&path, &at)?;
            // The new card is the next version of the card the yield is filed on. A yield on a
            // lane has none, and the API says why it takes no replace.
            let follows = match crate::line::person(lane.as_str()) {
                true => None,
                false => crate::plan::view(ctx.epoch()?, card).await?.line.subject,
            };
            if let Some(follows) = &follows {
                crate::line::check_replace(ctx.epoch()?, follows, &path).await?;
            }
            Some(types::ChildBody {
                file,
                follows,
                front: true,
                lane: lane.into(),
            })
        }
        (Drop | Resume | Escalate, None, None, None) => None,
        _ => return Err(Error::ReplacementArgs),
    };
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
        card: child,
    };
    let written = send_move(epoch, card, body, None).await?;
    ctx.answer(&written)
}

/// The loop escalates a stalled yield with a why alone.
pub(crate) async fn send(
    epoch: &Id,
    key: &std::path::Path,
    card: &Id,
    why: String,
) -> Result<types::Written, Error> {
    send_move(epoch, card, types::MoveBody { why, card: None }, Some(key)).await
}

async fn send_move(
    epoch: &Id,
    card: &Id,
    body: types::MoveBody,
    key: Option<&std::path::Path>,
) -> Result<types::Written, Error> {
    api::patiently(|| {
        let client = match key {
            Some(key) => api::client(Some(&crate::tokens::Token::short(
                key,
                epoch,
                None,
                "adjudicate",
                "yield:decide:epoch",
            )?))?,
            None => with(epoch, "adjudicate")?,
        };
        let (epoch, card, body) = (epoch.clone(), card.clone(), body.clone());
        Ok(async move { call!(client, take_move, epoch.as_str(), card.as_str(), &body) })
    })
    .await
}
