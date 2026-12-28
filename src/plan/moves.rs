//! A move carries the live work graph. A file can still name a shipped card,
//! and a replacement can have a wait that was never written into the file.

use std::path::PathBuf;

use super::{call, header::header_range, newest, read_health, with};
use crate::api::{self, Client, types};
use crate::git;
use crate::id::{Id, same};
use crate::{Ctx, Error};

#[derive(clap::Args)]
pub struct Move {
    #[arg(long, value_name = "EPOCH|limbo")]
    to: Id,
    /// One nonblank line explaining the move.
    #[arg(long)]
    reason: String,
    /// Take entries by their old full names instead of ids in the current epoch.
    #[arg(long, value_parser = ["limbo"])]
    from: Option<String>,
    /// Map a source lane to a destination lane. Repeat for each change.
    #[arg(long, value_name = "OLD=NEW", value_parser = lane)]
    lane: Vec<(Id, Id)>,
    /// Include every live work dependency and dependent.
    #[arg(required = true)]
    card: Vec<String>,
}

fn lane(text: &str) -> Result<(Id, Id), String> {
    let (old, new) = text.split_once('=').ok_or("give --lane OLD=NEW")?;
    Ok((old.parse()?, new.parse()?))
}

pub(super) fn name(pin: &types::Pin) -> &str {
    pin.reference
        .split_once('@')
        .map_or(&pin.reference, |(name, _)| name)
}

pub async fn limbo(ctx: &Ctx, archived: bool) -> Result<(), Error> {
    let list = call!(
        with(ctx.epoch()?, "read")?,
        get_limbo,
        archived.then_some(true)
    )?;
    if !ctx.json && list.entries.is_empty() {
        return Ok(());
    }
    ctx.show(&list, || {
        list.entries
            .iter()
            .map(|entry| {
                format!(
                    "{} {} {} {}",
                    name(&entry.file),
                    entry.lane,
                    entry.at,
                    entry.reason
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    })
}

enum Destination {
    Limbo,
    Epoch(Id),
}

impl Destination {
    async fn open(to: &Id) -> Result<Self, Error> {
        if same(to.as_str(), "limbo") {
            return Ok(Self::Limbo);
        }
        // Keep the spelling the API uses for the folder and new names.
        let epoch = read_health()
            .await?
            .open
            .into_iter()
            .find(|e| same(e, to.as_str()))
            .ok_or_else(|| Error::Input(format!("epoch {to} is not open")))?;
        Ok(Self::Epoch(epoch.parse().map_err(Error::Input)?))
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Limbo => "limbo",
            Self::Epoch(epoch) => epoch.as_str(),
        }
    }
}

enum Origin {
    Epoch { submitted: bool },
    Limbo { path: String },
}

struct Card {
    id: Id,
    lane: String,
    pin: types::Pin,
    origin: Origin,
}

impl Card {
    fn old(&self) -> &str {
        name(&self.pin)
    }

    fn new_name(&self, to: &Id) -> String {
        format!("cmrn:{to}:card/{}", self.id)
    }
}

#[derive(Default)]
struct Selection {
    cards: Vec<Card>,
    // Full old names in both directions of the check, including in limbo
    // where the same local id can occur in more than one epoch.
    edges: Vec<(String, String)>,
}

impl Selection {
    async fn epoch(read: &Client, epoch: &Id, ids: &[String]) -> Result<Self, Error> {
        let board = call!(read, get_board, epoch.as_str(), None)?;
        let live = board
            .cards
            .iter()
            .filter(|line| {
                line.subject.is_none()
                    && line.subject_lane.is_none()
                    && !matches!(
                        line.state,
                        types::StateWord::Shipped | types::StateWord::Cancelled
                    )
            })
            .collect::<Vec<_>>();

        let mut selected = Self::default();
        let mut problems = Vec::new();
        for given in ids {
            let id = given.parse::<Id>().map_err(Error::Input)?;
            let seen = call!(read, get_card, epoch.as_str(), id.as_str())?;
            let state = newest(&board, &seen);
            let types::RoleView::WorkView(work) = seen.detail.role else {
                problems.push(format!("{id} is not a work card"));
                continue;
            };
            if state != types::StateWord::Planned || !live.iter().any(|l| same(&l.card, given)) {
                problems.push(format!("{id} is {state}, not a live planned card"));
                continue;
            }
            if !same(&seen.line.card, given)
                || !same(name(&work.file), &format!("cmrn:{epoch}:card/{given}"))
            {
                return Err(Error::BadReply {
                    operation: "get_card",
                    why: format!("{id} pins {}", work.file.reference),
                });
            }
            selected.cards.push(Card {
                id: seen.line.card.parse().map_err(Error::Input)?,
                lane: seen.line.lane.clone(),
                pin: work.file,
                origin: Origin::Epoch {
                    submitted: seen.detail.submissions > 0,
                },
            });
            selected.edges.extend(work_edges(epoch, &seen.line, &live));
        }
        for line in &live {
            if !ids.iter().any(|id| same(id, &line.card)) {
                selected.edges.extend(work_edges(epoch, line, &live));
            }
        }
        selected.check(problems)
    }

    async fn limbo(read: &Client, names: &[String]) -> Result<Self, Error> {
        let list = call!(read, get_limbo, Some(true))?;
        let mut live: Vec<_> = list
            .entries
            .into_iter()
            .filter(|e| e.moved.is_none())
            .collect();
        let mut selected = Self::default();
        for entry in &live {
            for wait in &entry.waits_on {
                selected
                    .edges
                    .push((name(&entry.file).to_owned(), wait.clone()));
            }
        }
        let mut problems = Vec::new();
        for old in names {
            let Some(index) = live.iter().position(|e| same(name(&e.file), old)) else {
                problems.push(format!(
                    "{old} is not in limbo. Give the old name from cm limbo list --archived"
                ));
                continue;
            };
            let entry = live.swap_remove(index);
            let (_, id) = card_pin(name(&entry.file))
                .ok_or_else(|| Error::Input(format!("invalid card name {old}")))?;
            selected.cards.push(Card {
                id: id.parse().map_err(Error::Input)?,
                lane: entry.lane,
                pin: entry.file,
                origin: Origin::Limbo { path: entry.path },
            });
        }
        selected.check(problems)
    }

    /// Follow waits both ways to name the whole missing set in one refusal.
    fn check(self, mut problems: Vec<String>) -> Result<Self, Error> {
        let mut connected: Vec<_> = self.cards.iter().map(Card::old).collect();
        let mut next = 0;
        while let Some(&at) = connected.get(next) {
            for (a, b) in &self.edges {
                let other = if same(a, at) {
                    b
                } else if same(b, at) {
                    a
                } else {
                    continue;
                };
                if !connected.iter().any(|n| same(n, other)) {
                    connected.push(other);
                }
            }
            next += 1;
        }
        let missing = &connected[self.cards.len()..];
        if !missing.is_empty() {
            problems.push(format!(
                "move the connected work cards together. Add {}",
                missing.join(" ")
            ));
        }
        for (i, card) in self.cards.iter().enumerate() {
            if self.cards[..i].iter().any(|c| c.id == card.id) {
                problems.push(format!("more than one card would have id {}", card.id));
            }
        }
        if !problems.is_empty() {
            return Err(Error::Input(problems.join("\n")));
        }
        Ok(self)
    }

    fn publish(&self, to: &Id, requests: &mut [types::MoveCard]) -> Result<git::Oid, Error> {
        let folder = std::env::var_os("CM_CARDS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let cards = PathBuf::from("cards");
                if cards.is_dir() {
                    cards
                } else {
                    PathBuf::from(".")
                }
            });
        let (root, prefix) = git::folder(&folder)?;
        let tip = git::main_tip(&root)?;
        let mut files = Vec::new();
        for (card, request) in self.cards.iter().zip(requests.iter_mut()) {
            let path = match &card.origin {
                Origin::Epoch { .. } => {
                    let (epoch, id) = card_pin(card.old())
                        .ok_or_else(|| Error::Input(format!("invalid card name {}", card.old())))?;
                    format!("{prefix}{epoch}/{id}.md")
                }
                Origin::Limbo { path } => path.clone(),
            };
            let (_, source) = git::pinned(&root, &card.pin, vec![path])?;
            let pin = git::Oid::parse(&source.commit).map_err(Error::Input)?;
            if !git::ancestor(&root, &pin, &tip)? {
                return Err(Error::Input(format!("{pin} is not on origin/main")));
            }
            if matches!(card.origin, Origin::Epoch { .. }) {
                request.source = Some(source.commit);
            }
            let mut waits = Vec::new();
            for (from, on) in &self.edges {
                if same(from, card.old()) {
                    let other = self
                        .cards
                        .iter()
                        .find(|c| same(c.old(), on))
                        .ok_or_else(|| Error::Input(format!("missing dependency {on}")))?;
                    let new = other.new_name(to);
                    if !waits.contains(&new) {
                        waits.push(new);
                    }
                }
            }
            let text = rewrite(
                source.text,
                &card.new_name(to),
                request.lane.as_deref(),
                &waits,
            )
            .map_err(|why| Error::Input(format!("{}: {why}", source.path)))?;
            files.push(git::MovedFile {
                path: format!("{prefix}{to}/{}.md", card.id),
                text,
                from: card.old().to_owned(),
            });
        }
        let commit = git::publish_move(&root, tip, &files)?;
        for (file, request) in files.into_iter().zip(requests) {
            request.file = Some(git::file_body(file.path, &commit, file.text));
        }
        Ok(commit)
    }
}

fn work_edges(
    epoch: &Id,
    line: &types::CardLine,
    live: &[&types::CardLine],
) -> Vec<(String, String)> {
    line.waits_on
        .iter()
        .filter_map(|wait| {
            let other = live.iter().find(|l| same(&l.card, &wait.card))?;
            Some((
                format!("cmrn:{epoch}:card/{}", line.card),
                format!("cmrn:{epoch}:card/{}", other.card),
            ))
        })
        .collect()
}

impl Move {
    pub async fn run(self, ctx: &Ctx) -> Result<(), Error> {
        let epoch = ctx.epoch()?;
        let from = self.from.as_deref().unwrap_or(epoch.as_str());
        if same(from, self.to.as_str()) {
            return Err(Error::Input(
                "the source and destination must differ".into(),
            ));
        }
        if self.reason.trim().is_empty() || self.reason.contains(['\r', '\n']) {
            return Err(Error::Input("give one nonblank line for --reason".into()));
        }
        let read = with(epoch, "read")?;
        let selected = match self.from {
            Some(_) => Selection::limbo(&read, &self.card).await?,
            None => Selection::epoch(&read, epoch, &self.card).await?,
        };
        let mut cards: Vec<_> = selected
            .cards
            .iter()
            .map(|card| types::MoveCard {
                id: match card.origin {
                    Origin::Epoch { .. } => card.id.to_string(),
                    Origin::Limbo { .. } => card.old().to_owned(),
                },
                lane: None,
                file: None,
                model: None,
                source: None,
            })
            .collect();
        let destination = Destination::open(&self.to).await?;
        if let Destination::Epoch(to) = &destination {
            self.lanes(&read, to, &selected.cards, &mut cards).await?;
        }
        let admin = selected
            .cards
            .iter()
            .any(|c| matches!(c.origin, Origin::Epoch { submitted: true }));
        let writer = with(epoch, if admin { "admin" } else { "plan" })?;
        let commit = match &destination {
            Destination::Limbo => None,
            Destination::Epoch(to) => Some(selected.publish(to, &mut cards)?),
        };
        let body = types::TransferBody {
            from: from.to_owned(),
            to: destination.as_str().to_owned(),
            reason: self.reason,
            cards,
        };
        let reply = call!(writer, move_cards, &body).inspect_err(|_| {
            if let Some(commit) = &commit {
                eprintln!("cm: the files are on origin/main at {commit}");
            }
        })?;
        ctx.show(&reply, || {
            let mut lines: Vec<_> = selected
                .cards
                .iter()
                .map(|card| {
                    let to = match &destination {
                        Destination::Limbo => "limbo".to_owned(),
                        Destination::Epoch(to) => card.new_name(to),
                    };
                    format!("{} -> {to}", card.old())
                })
                .collect();
            if let Some(commit) = commit {
                lines.push(format!("commit {commit}"));
            }
            lines.join("\n")
        })
    }

    async fn lanes(
        &self,
        read: &Client,
        to: &Id,
        cards: &[Card],
        requests: &mut [types::MoveCard],
    ) -> Result<(), Error> {
        let board = call!(read, get_board, to.as_str(), None)?;
        let mut problems = Vec::new();
        for (i, (old, _)) in self.lane.iter().enumerate() {
            if self.lane[..i].iter().any(|(key, _)| key == old) {
                problems.push(format!("--lane maps {old} more than once"));
            }
        }
        for (card, request) in cards.iter().zip(requests) {
            let lane = self
                .lane
                .iter()
                .find(|(old, _)| same(old.as_str(), &card.lane))
                .map_or(card.lane.as_str(), |(_, new)| new.as_str());
            if let Some(found) = board.lanes.iter().find(|l| same(&l.lane, lane)) {
                request.lane = Some(found.lane.clone());
            } else {
                problems.push(format!("{}: {to} has no lane {lane}", card.old()));
            }
            if board
                .cards
                .iter()
                .any(|line| same(&line.card, card.id.as_str()))
            {
                problems.push(format!("{to} already has card {}", card.id));
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(Error::Input(problems.join("\n")))
        }
    }
}

/// The epoch and card a reference names, `cmrn:<epoch>:card/<card>`, with or without its
/// `@<commit>`; none when it names no card.
fn card_pin(reference: &str) -> Option<(&str, &str)> {
    let (in_epoch, card) = reference.strip_prefix("cmrn:")?.split_once(":card/")?;
    Some((
        in_epoch,
        card.split_once('@').map_or(card, |(card, _)| card),
    ))
}

/// Update the name, explicit lane and live waits, leaving comments, other fields and the
/// Markdown (including any further +++ lines) byte for byte as pinned.
fn rewrite(
    mut text: String,
    name: &str,
    lane: Option<&str>,
    waits: &[String],
) -> Result<String, String> {
    #[derive(serde::Deserialize)]
    struct Fields {
        name: toml::Spanned<String>,
        lane: Option<toml::Spanned<String>>,
        relies_on: Option<toml::Spanned<Vec<String>>>,
    }
    let header = header_range(&text).map_err(|e| e.to_string())?;
    let fields: Fields = toml::from_str(&text[header.clone()]).map_err(|e| e.to_string())?;
    // Both names and waits contain only validated ids and fixed punctuation.
    let names = waits
        .iter()
        .map(|n| format!("\"{n}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let mut edits = vec![(fields.name.span(), format!("\"{name}\""))];
    if let (Some(old), Some(lane)) = (fields.lane, lane)
        && old.get_ref() != lane
    {
        edits.push((old.span(), toml::Value::from(lane).to_string()));
    }
    match fields.relies_on {
        Some(old) => edits.push((old.span(), format!("[{names}]"))),
        None => {
            let newline = if text.starts_with("+++\r\n") {
                "\r\n"
            } else {
                "\n"
            };
            edits.push((0..0, format!("relies_on = [{names}]{newline}")));
        }
    }
    edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
    for (range, value) in edits {
        text.replace_range(header.start + range.start..header.start + range.end, &value);
    }
    Ok(text)
}
