//! A card line: every version of one work card, across the epochs cm reads. Before `cm card
//! create` or `cm child` registers another version, it counts the line's refusals since the
//! line last shipped or the owner last answered for it. At two it registers nothing, and puts
//! one question to the owner instead: a stop card on the `owner` lane holding the line's
//! history. Nobody writes another version until the owner answers it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::api;
use crate::api::types::{
    self, Board, CardView, EventView, FormView, Logged, Receipt, RemedyWord, RoleView, StateView,
    StateWord, VerbWord, VerdictWord, WhyWord,
};
use crate::board::PEOPLE;
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::spend::{Charged, charged};
use crate::tokens;

/// The refusals since the line last shipped or was answered that stop it.
const STOPS_AT: usize = 2;

/// A version about to be registered.
pub struct New<'a> {
    pub card: &'a Id,
    pub lane: &'a Id,
    /// Its file on disk, in `<cards folder>/<epoch>/`.
    pub file: &'a Path,
    /// The command's epoch: its token folder holds the read and plan tokens.
    pub epoch: &'a Id,
    /// The card a child is written under, for `cm child`.
    pub under: Option<&'a str>,
}

/// Counts the refusals of the line `new` belongs to. Under two, says the owner's answer if
/// the line has one and returns; at two, files the line's stop card unless one is live, and
/// refuses the version.
pub async fn check(new: New<'_>) -> Result<(), Error> {
    if PEOPLE.iter().any(|lane| same(lane, new.lane.as_str())) {
        return Ok(());
    }
    let epochs = read(new.file, new.epoch).await?;
    let line = Line::find(&epochs, new.card.as_str(), new.under);
    let versions = line.versions(new.epoch, &epochs).await?;
    let stops = line.stops(new.epoch, &epochs).await?;
    let since = versions
        .iter()
        .filter_map(|v| v.shipped)
        .chain(stops.iter().filter_map(|s| match &s.standing {
            Standing::Answered { at, .. } => Some(*at),
            Standing::Live | Standing::Dropped => None,
        }))
        .max()
        .unwrap_or(0);
    let refusals = versions
        .iter()
        .flat_map(|v| &v.refusals)
        .filter(|r| r.at() > since)
        .count();
    if refusals < STOPS_AT {
        let answered = stops.iter().rev().find_map(|s| match &s.standing {
            Standing::Answered { at, answer } if *at == since => Some((&s.card, answer)),
            Standing::Answered { .. } | Standing::Live | Standing::Dropped => None,
        });
        if let Some((card, answer)) = answered {
            eprintln!("The owner answered {card}, the stop card of this line: {answer}");
        }
        return Ok(());
    }
    let history = rows(&versions);
    let stop = match stops.iter().find(|s| matches!(s.standing, Standing::Live)) {
        Some(live) => Stop::Live(live.card.clone()),
        None => file(&new, &epochs, &versions, refusals, &history).await,
    };
    Err(Error::LineStopped(Box::new(Stopped { history, stop })))
}

/// The line was refused twice: its history, and its stop card.
#[derive(Debug)]
pub struct Stopped {
    history: String,
    stop: Stop,
}

/// The line's stop card.
#[derive(Debug)]
pub enum Stop {
    /// Filed now, on `owner` in that epoch.
    Filed { card: String, epoch: Id },
    /// Already waiting for the owner: nothing filed.
    Live(String),
    /// Written but not filed: its text, and why.
    Unfiled {
        card: String,
        text: String,
        why: Box<Error>,
    },
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let card = match &self.stop {
            Stop::Filed { card, .. } | Stop::Live(card) | Stop::Unfiled { card, .. } => card,
        };
        writeln!(f, "the card line's versions:\n{}", self.history)?;
        write!(
            f,
            "This line has been refused twice. It is the owner's: nobody writes another version until the owner answers {card}."
        )?;
        match &self.stop {
            Stop::Filed { card, epoch } => {
                write!(f, "\nfiled {card} on owner in epoch {epoch}")
            }
            Stop::Live(card) => write!(f, "\n{card} is already waiting: nothing filed"),
            Stop::Unfiled { card, text, why } => write!(
                f,
                "\ncould not file {card}: {why}\nits text, to file by hand:\n{text}"
            ),
        }
    }
}

/// One epoch as read: its events and its board.
struct Epoch {
    name: Id,
    events: Vec<Logged>,
    board: Board,
}

/// Every epoch cm reads for a line: each folder beside the new card's folder that names one,
/// each with a read token in the token folder, and the command's. One read token reads
/// them all. One that can't be read stops the registration; one whose events were pruned
/// is read as holding no versions, and said.
async fn read(file: &Path, epoch: &Id) -> Result<Vec<Epoch>, Error> {
    let mut names: BTreeMap<String, Id> = BTreeMap::new();
    names.insert(epoch.as_str().to_ascii_lowercase(), epoch.clone());
    if let Some(cards) = cards_folder(file)? {
        for entry in std::fs::read_dir(&cards).map_err(|e| Error::io(&cards, e))? {
            let entry = entry.map_err(|e| Error::io(&cards, e))?;
            let is_dir = entry
                .file_type()
                .map_err(|e| Error::io(&cards, e))?
                .is_dir();
            if let (true, Some(Ok(name))) = (is_dir, entry.file_name().to_str().map(str::parse)) {
                let name: Id = name;
                names.insert(name.as_str().to_ascii_lowercase(), name);
            }
        }
    }
    for name in tokens::readable()? {
        names.insert(name.as_str().to_ascii_lowercase(), name);
    }
    let client = with(epoch, "read")?;
    let mut epochs = Vec::new();
    for name in names.into_values() {
        let unread = |why: Error| {
            Error::Input(format!(
                "epoch {name} can't be read, so this card line's refusals can't be counted: {why}"
            ))
        };
        let events = call!(client, list_events, name.as_str(), None, None).map_err(unread)?;
        let board = call!(client, get_board, name.as_str(), None).map_err(unread)?;
        let events = match events.entries.iter().any(|e| e.verb == VerbWord::Prune) {
            true => {
                eprintln!("cm: epoch {name}'s events were pruned: none of its cards is counted");
                Vec::new()
            }
            false => events.entries,
        };
        epochs.push(Epoch {
            name,
            events,
            board,
        });
    }
    Ok(epochs)
}

/// The folder that holds the epochs' card folders: the parent of the file's folder.
fn cards_folder(file: &Path) -> Result<Option<PathBuf>, Error> {
    let file = std::path::absolute(file).map_err(|e| Error::io(file, e))?;
    Ok(file.parent().and_then(Path::parent).map(Path::to_path_buf))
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

/// `rest` after `prefix`, without regard to ASCII case.
fn after<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    same(head, prefix).then(|| &text[prefix.len()..])
}

/// Whether `text` is one or more ASCII digits.
fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

/// The subject of a bug card `<card>~bug~N`.
fn bug_subject(card: &str) -> Option<String> {
    let lower = card.to_ascii_lowercase();
    let (subject, n) = lower.rsplit_once("~bug~")?;
    (!subject.is_empty() && digits(n)).then(|| subject.to_owned())
}

/// Whether `gate` is `<card>~<name>~N`, a card cm made on `card`; with `name`, that one.
fn gate_of(gate: &str, card: &str, name: Option<&str>) -> bool {
    let Some(rest) = after(gate, &format!("{card}~")) else {
        return false;
    };
    match rest.rsplit_once('~') {
        Some((kind, n)) => {
            digits(n) && !kind.contains('~') && name.is_none_or(|name| same(kind, name))
        }
        None => false,
    }
}

/// A work card's create event.
struct Created {
    epoch: usize,
    card: String,
    lane: String,
    at: u64,
    actor: String,
    parent: Option<String>,
}

/// The work cards the epochs' events created, in order.
fn created(epochs: &[Epoch]) -> Vec<Created> {
    let mut made = Vec::new();
    for (index, epoch) in epochs.iter().enumerate() {
        for row in &epoch.events {
            if let (Some(EventView::CreateView(event)), Some(Receipt::Created(receipt))) =
                (&row.event, &row.receipt)
            {
                made.push(Created {
                    epoch: index,
                    card: receipt.card.clone(),
                    lane: event.lane.clone(),
                    at: row.at,
                    actor: row.actor.clone(),
                    parent: event.parent.as_ref().map(|p| p.card.clone()),
                });
            }
        }
    }
    made
}

/// The line: the stems of its versions' ids, and every work card created in the epochs.
struct Line {
    stems: BTreeSet<String>,
    created: Vec<Created>,
}

impl Line {
    /// The line of `card`, and for a child, of the bug card's subject it is written under.
    /// A child under a bug card on a version joins the line, and the line of a version
    /// written as such a child joins too, until nothing more does.
    fn find(epochs: &[Epoch], card: &str, under: Option<&str>) -> Self {
        let created = created(epochs);
        let mut stems = BTreeSet::from([stem(card)]);
        if let Some(subject) = under.and_then(bug_subject) {
            stems.insert(stem(&subject));
        }
        loop {
            let before = stems.len();
            for made in created.iter().filter(|c| !person(&c.lane)) {
                let Some(subject) = made.parent.as_deref().and_then(bug_subject) else {
                    continue;
                };
                let (child, subject) = (stem(&made.card), stem(&subject));
                if stems.contains(&child) || stems.contains(&subject) {
                    stems.insert(child);
                    stems.insert(subject);
                }
            }
            if stems.len() == before {
                return Self { stems, created };
            }
        }
    }

    /// Every version: each work card off the people's lanes whose stem is the line's, read.
    async fn versions(&self, token: &Id, epochs: &[Epoch]) -> Result<Vec<Version>, Error> {
        let mut versions = Vec::new();
        let members: Vec<&Created> = self
            .created
            .iter()
            .filter(|c| !person(&c.lane) && self.stems.contains(&stem(&c.card)))
            .collect();
        let client = with(token, "read")?;
        let mut costs = BTreeMap::new();
        for (index, epoch) in epochs.iter().enumerate() {
            let cards: Vec<&str> = members
                .iter()
                .filter(|c| c.epoch == index)
                .map(|c| c.card.as_str())
                .collect();
            if !cards.is_empty() {
                let found = charged(&epoch.name, &epoch.board.cards, &epoch.events, &cards)?;
                costs.insert(index, found);
            }
        }
        for made in members {
            let epoch = &epochs[made.epoch];
            let view: CardView = call!(client, get_card, epoch.name.as_str(), &made.card)?;
            let mut refusals = Vec::new();
            for row in &epoch.events {
                let Some(EventView::VerdictView(verdict)) = &row.event else {
                    continue;
                };
                if !gate_of(&verdict.card, &made.card, None) {
                    continue;
                }
                if gate_of(&verdict.card, &made.card, Some("pre"))
                    && verdict.verdict == VerdictWord::Fix
                {
                    refusals.push(Refusal::Preflight {
                        at: row.at,
                        verdict: verdict.card.clone(),
                        fizzle: fizzle(&verdict.findings),
                    });
                }
                for bug in row.opened.iter().filter(|b| bug_subject(b).is_some()) {
                    let seen: CardView = call!(client, get_card, epoch.name.as_str(), bug)?;
                    if let RoleView::BugView(role) = &seen.detail.role
                        && role.why == WhyWord::CapRounds
                    {
                        refusals.push(Refusal::RoundCap {
                            at: row.at,
                            verdict: verdict.card.clone(),
                            bug: bug.clone(),
                        });
                    }
                }
            }
            let shipped = (view.line.state == StateWord::Shipped).then(|| last(&view));
            let ending = ending(&epoch.events, &made.card, view.line.state);
            let cost = costs
                .get_mut(&made.epoch)
                .and_then(|c| c.remove(&made.card.to_ascii_lowercase()));
            versions.push(Version {
                epoch: epoch.name.clone(),
                card: made.card.clone(),
                at: made.at,
                actor: made.actor.clone(),
                refusals,
                ending,
                shipped,
                charged: cost,
                open_bug: open_bug(&epoch.board, &made.card),
            });
        }
        versions.sort_by_key(|v| v.at);
        Ok(versions)
    }

    /// Every stop card of the line: an `owner` card `<stem>-stopped` or
    /// `<stem>-stopped-<n>`, read.
    async fn stops(&self, token: &Id, epochs: &[Epoch]) -> Result<Vec<StopCard>, Error> {
        let client = with(token, "read")?;
        let mut stops = Vec::new();
        for made in self.created.iter().filter(|c| same(&c.lane, "owner")) {
            let card = made.card.to_ascii_lowercase();
            let named = self.stems.iter().any(|stem| {
                after(&card, &format!("{stem}-stopped")).is_some_and(|rest| {
                    rest.is_empty() || rest.strip_prefix('-').is_some_and(digits)
                })
            });
            if !named {
                continue;
            }
            let epoch = &epochs[made.epoch];
            let view: CardView = call!(client, get_card, epoch.name.as_str(), &made.card)?;
            let standing = match view.line.state {
                StateWord::Planned | StateWord::Working | StateWord::Submitted => Standing::Live,
                StateWord::Cancelled => Standing::Dropped,
                StateWord::Shipped => Standing::Answered {
                    at: last(&view),
                    answer: answer(&view),
                },
            };
            stops.push(StopCard {
                card: made.card.clone(),
                standing,
            });
        }
        Ok(stops)
    }
}

/// Whether a person works the lane.
fn person(lane: &str) -> bool {
    PEOPLE.iter().any(|p| same(p, lane))
}

/// The time of a card's last event: when a shipped card shipped.
fn last(view: &CardView) -> u64 {
    view.history.iter().map(|e| e.at).max().unwrap_or(0)
}

/// The owner's answer as a shipped stop card's history holds it: the last note, or a
/// forced ship's reason, whichever came last.
fn answer(view: &CardView) -> String {
    let mut answer = view.detail.notes.last().map(|n| n.note.clone());
    for row in &view.history {
        match &row.event {
            Some(EventView::NoteEvent(note)) => answer = Some(note.note.clone()),
            Some(EventView::ForceView(force)) if matches!(force.form, FormView::ShipForm(_)) => {
                answer = Some(force.reason.clone());
            }
            _ => {}
        }
    }
    answer.unwrap_or_else(|| "(shipped with no note)".to_owned())
}

/// A preflight refusal's first `fizzle:` line, from its first finding that has one; else
/// its first finding's first line.
fn fizzle(findings: &[types::FindingView]) -> String {
    findings
        .iter()
        .flat_map(|f| f.text.lines())
        .map(str::trim)
        .find(|line| line.starts_with("fizzle:"))
        .or_else(|| findings.first().and_then(|f| f.text.lines().next()))
        .map_or_else(|| "(no findings)".to_owned(), ToOwned::to_owned)
}

/// How a version ended, as the events and its board state say: a replace before a cancel,
/// since a replace cancels it too.
fn ending(events: &[Logged], card: &str, state: StateWord) -> Ending {
    let on = |bug: &str| bug_subject(bug).is_some_and(|s| same(&s, card));
    let mut cancelled = None;
    for row in events {
        match (&row.event, &row.receipt) {
            (Some(EventView::SubmitView(submit)), _)
                if submit.result == Some(RemedyWord::Replace) && on(&submit.card) =>
            {
                return Ending::Replaced;
            }
            (Some(EventView::ForceView(force)), _) => match &force.form {
                FormView::ShipForm(ship)
                    if ship.result == Some(RemedyWord::Replace) && on(&force.card) =>
                {
                    return Ending::Replaced;
                }
                FormView::CancelForm(_) if same(&force.card, card) => {
                    cancelled = Some(force.reason.clone());
                }
                _ => {}
            },
            (Some(EventView::CancelView(cancel)), Some(Receipt::Cancelled(receipt)))
                if receipt.cards.iter().any(|c| same(c, card)) =>
            {
                cancelled = Some(cancel.reason.clone());
            }
            _ => {}
        }
    }
    cancelled.map_or(Ending::Stands(state), Ending::Cancelled)
}

/// A live bug card on `card`, as its epoch's board shows it.
fn open_bug(board: &Board, card: &str) -> Option<String> {
    board
        .cards
        .iter()
        .find(|line| {
            line.subject.as_deref().is_some_and(|s| same(s, card))
                && bug_subject(&line.card).is_some()
        })
        .map(|line| line.card.clone())
}

/// One version of the line, as read.
struct Version {
    epoch: Id,
    card: String,
    at: u64,
    actor: String,
    refusals: Vec<Refusal>,
    ending: Ending,
    /// When it shipped, if it did.
    shipped: Option<u64>,
    charged: Option<Charged>,
    open_bug: Option<String>,
}

/// A refusal of a version.
enum Refusal {
    /// A preflight's `fix`: its verdict card and the `fizzle:` line of its findings.
    Preflight {
        at: u64,
        verdict: String,
        fizzle: String,
    },
    /// A review verdict that opened a bug card for the round cap.
    RoundCap {
        at: u64,
        verdict: String,
        bug: String,
    },
}

impl Refusal {
    fn at(&self) -> u64 {
        match self {
            Self::Preflight { at, .. } | Self::RoundCap { at, .. } => *at,
        }
    }
}

/// How a version stands, beyond its refusals.
enum Ending {
    /// A bug card's `replace` handed it on.
    Replaced,
    /// Cancelled, with the cancel's reason.
    Cancelled(String),
    /// Its board state.
    Stands(StateWord),
}

/// A stop card of the line.
struct StopCard {
    card: String,
    standing: Standing,
}

enum Standing {
    /// Planned, working or submitted: waiting for the owner.
    Live,
    /// Shipped: answered, then, with what.
    Answered { at: u64, answer: String },
    /// Cancelled unanswered.
    Dropped,
}

/// The time `at` as `YYYY-MM-DD HH:MM UTC`.
pub fn utc(at: u64) -> String {
    match i64::try_from(at).map(time::OffsetDateTime::from_unix_timestamp) {
        Ok(Ok(at)) => format!("{} {:02}:{:02} UTC", at.date(), at.hour(), at.minute()),
        Ok(Err(_)) | Err(_) => format!("{at} (seconds since 1970)"),
    }
}

/// A row per version, oldest first.
fn rows(versions: &[Version]) -> String {
    let rows: Vec<String> = versions
        .iter()
        .map(|v| {
            let mut parts = vec![format!("registered {} by {}", utc(v.at), v.actor)];
            for refusal in &v.refusals {
                parts.push(match refusal {
                    Refusal::Preflight {
                        verdict, fizzle, ..
                    } => format!("preflight {verdict} refused it: {fizzle}"),
                    Refusal::RoundCap { verdict, bug, .. } => {
                        format!("round cap: verdict {verdict}, bug card {bug}")
                    }
                });
            }
            parts.push(match &v.ending {
                Ending::Replaced => "replaced".to_owned(),
                Ending::Cancelled(reason) => format!("cancelled: {reason}"),
                Ending::Stands(state) => state.to_string(),
            });
            parts.push(match &v.charged {
                Some(Charged {
                    runs,
                    cost_usd: Some(cost),
                }) => match runs {
                    1 => format!("${cost:.2} over 1 run"),
                    runs => format!("${cost:.2} over {runs} runs"),
                },
                Some(Charged { cost_usd: None, .. }) | None => "unpriced".to_owned(),
            });
            format!("- {} (epoch {}): {}", v.card, v.epoch, parts.join("; "))
        })
        .collect();
    rows.join("\n")
}

/// The stop card's text.
fn text(stem: &str, repo: &str, refusals: usize, versions: &[Version], history: &str) -> String {
    let settles =
        versions
            .last()
            .and_then(|v| v.open_bug.as_deref())
            .map_or(String::new(), |bug| {
                format!(
                    " Its newest version's bug card {bug} is open: answering this settles it too."
                )
            });
    format!(
        "+++\ntitle = {title}\nclasses = [\"owner-question\"]\nrepo = {repo}\nrelies_on = []\n+++\n\n\
         The card line {stem} was refused {refusals} times and stops until the owner answers this card.{settles}\n\n\
         {history}\n\n\
         ## Outcome\n\nThe owner says what happens to the line: drop it, or what the next version must change.\n\n\
         ## Acceptance\n\nAn answer from the owner.\n",
        title = toml_string(&format!(
            "The card line {stem} stopped after {refusals} refusals: what next?"
        )),
        repo = toml_string(repo),
    )
}

/// `text` as a TOML basic string.
fn toml_string(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

/// The `repo` a card file's `+++` header names.
fn repo_of(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let header = text.strip_prefix("+++\n")?;
    let (header, _) = header.split_once("\n+++")?;
    let table: toml::Table = toml::from_str(header).ok()?;
    table.get("repo")?.as_str().map(ToOwned::to_owned)
}

/// Writes the line's stop card and files it on `owner` in the epoch of its newest version,
/// with the plan token. Whatever stops the filing is said, with the card's text.
async fn file(
    new: &New<'_>,
    epochs: &[Epoch],
    versions: &[Version],
    refusals: usize,
    history: &str,
) -> Stop {
    let (Some(oldest), Some(newest)) = (versions.first(), versions.last()) else {
        return Stop::Unfiled {
            card: "(none)".to_owned(),
            text: String::new(),
            why: Box::new(Error::Input("the line has no version".to_owned())),
        };
    };
    let stem = stem(&oldest.card);
    let cards = match cards_folder(new.file) {
        Ok(Some(cards)) => cards,
        Ok(None) => PathBuf::from("."),
        Err(error) => {
            return Stop::Unfiled {
                card: format!("{stem}-stopped"),
                text: String::new(),
                why: Box::new(error),
            };
        }
    };
    let taken: BTreeSet<String> = created(epochs)
        .into_iter()
        .map(|c| c.card.to_ascii_lowercase())
        .collect();
    let folder = cards.join(newest.epoch.as_str());
    let card = std::iter::once(format!("{stem}-stopped"))
        .chain((2u32..).map(|n| format!("{stem}-stopped-{n}")))
        .find(|id| !taken.contains(id) && !folder.join(format!("{id}.md")).exists())
        .unwrap_or_else(|| format!("{stem}-stopped"));
    let newest_file = folder.join(format!("{}.md", newest.card));
    let Some(repo) = repo_of(&newest_file).or_else(|| repo_of(new.file)) else {
        return Stop::Unfiled {
            card,
            text: String::new(),
            why: Box::new(Error::Input(format!(
                "neither {} nor {} names a repo",
                newest_file.display(),
                new.file.display()
            ))),
        };
    };
    let text = text(&stem, &repo, refusals, versions, history);
    match register(new, &newest.epoch, &card, &text).await {
        Ok(()) => Stop::Filed {
            card,
            epoch: newest.epoch.clone(),
        },
        Err(why) => Stop::Unfiled {
            card,
            text,
            why: Box::new(why),
        },
    }
}

/// Puts the stop card's file alone on origin's main, in `<cards folder>/<epoch>/`, without
/// moving the checkout, and creates it on `owner` with the plan token.
async fn register(new: &New<'_>, epoch: &Id, card: &str, text: &str) -> Result<(), Error> {
    let plan = with(new.epoch, "plan")?;
    let id: Id = card.parse().map_err(Error::Input)?;
    let (root, path) = git::locate(new.file)?;
    let cards = Path::new(&path)
        .parent()
        .and_then(Path::parent)
        .unwrap_or(Path::new(""));
    let path = cards.join(epoch.as_str()).join(format!("{id}.md"));
    let path = path
        .to_str()
        .ok_or_else(|| Error::Input(format!("{} is not UTF-8", path.display())))?;
    let file = git::put_on_main(&root, path, text)?;
    let body = types::CardBody {
        file,
        lane: "owner".to_owned(),
    };
    call!(plan, create_card, epoch.as_str(), id.as_str(), &body)?;
    Ok(())
}

/// The card a bare claim holds, when it is a working bug card: found on the board by its
/// open claim. `None` when no working bug card names it.
pub async fn claimed_bug(epoch: &Id, claim: &str) -> Result<Option<String>, Error> {
    let client = with(epoch, "read")?;
    let board = call!(client, get_board, epoch.as_str(), None)?;
    for line in board
        .cards
        .iter()
        .filter(|l| l.state == StateWord::Working && bug_subject(&l.card).is_some())
    {
        let view: CardView = call!(client, get_card, epoch.as_str(), &line.card)?;
        if let StateView::ClaimView(held) = &view.detail.standing
            && held.claim.as_deref() == Some(claim)
        {
            return Ok(Some(line.card.clone()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::{bug_subject, gate_of, stem};

    #[test]
    fn a_line_is_named_without_one_trailing_number() {
        assert_eq!(stem("topic-tests-4"), "topic-tests");
        assert_eq!(stem("Topic-Tests"), "topic-tests");
        assert_eq!(stem("x-2-3"), "x-2");
        assert_eq!(stem("x-"), "x-");
        assert_eq!(stem("-2"), "-2");
    }

    #[test]
    fn a_gate_and_a_bug_are_known_by_their_suffix() {
        assert!(gate_of("x~pre~1", "x", Some("pre")));
        assert!(gate_of("X~Review~2", "x", None));
        assert!(!gate_of("x-2~pre~1", "x", None));
        assert!(!gate_of("x~pre~1~bug~1", "x", None));
        assert!(!gate_of("x~pre~", "x", None));
        assert_eq!(bug_subject("x-2~bug~1").as_deref(), Some("x-2"));
        assert_eq!(bug_subject("x~pre~1"), None);
    }
}
