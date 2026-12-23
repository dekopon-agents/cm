//! A card line: every version of one work card, across the epochs cm reads. Before `cm card
//! create` or `cm child` registers another version, it counts the line's refusals since the
//! line last shipped or the owner last answered for it. At two it registers nothing, and puts
//! one question to the owner instead: a stop card on the `owner` lane holding the line's
//! history. For `cm decide replace`, the adjudicator escalates the yield instead of filing.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use crate::api;
use crate::api::types::{
    self, Board, CardView, EventView, FileBody, FormView, Logged, Problem, ProblemPlainCode,
    Receipt, RemedyWord, RoleView, StateView, StateWord, VerbWord, VerdictWord, WhyWord,
};
use crate::board::PEOPLE;
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::{Id, same};
use crate::plan::{Header, call, with};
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
    /// The command's epoch: its read token reads the line.
    pub epoch: &'a Id,
    /// The card a child is written under, including a yield being replaced.
    pub under: Option<&'a str>,
}

/// What a stopped line needs to print its history or file its stop card.
struct RefusedLine {
    checkout: Checkout,
    epochs: Vec<Epoch>,
    versions: Vec<Version>,
    refusals: usize,
    live: Option<StopCard>,
}

impl RefusedLine {
    /// The versions, priced from runs read with the read token of `epoch`, the command's.
    async fn history(&self, epoch: &Id) -> String {
        let costs = costs(epoch, &self.epochs, &self.versions).await;
        rows(&self.versions, Some(&costs))
    }
}

/// Count without writing. Below the limit, print the answer that restarted the count, if any.
async fn count(new: &New<'_>) -> Result<Option<RefusedLine>, Error> {
    if person(new.lane.as_str()) {
        return Ok(None);
    }
    let mut checkout = Checkout::of(new.file)?;
    let epochs = read(&checkout, new.epoch).await?;
    let line = Line::find(&epochs, new.card.as_str(), new.under);
    let versions = line.versions(new.epoch, &epochs).await?;
    let stops = line.stops(new.epoch, &epochs, &mut checkout).await?;
    // What starts the count again: each shipped version, and each answered stop card.
    let resets: Vec<(Mark, Option<(&str, &str)>)> = versions
        .iter()
        .filter_map(|v| v.shipped.map(|at| (at, None)))
        .chain(stops.iter().filter_map(|s| match &s.standing {
            Standing::Answered { at, answer } => {
                Some((*at, Some((s.card.as_str(), answer.as_str()))))
            }
            Standing::Live | Standing::Dropped => None,
        }))
        .collect();
    let refusals = versions
        .iter()
        .flat_map(|v| &v.refusals)
        .filter(|r| resets.iter().all(|(reset, _)| r.at().after(reset)))
        .count();
    if refusals < STOPS_AT {
        let latest = resets.iter().max_by(|a, b| a.0.order(&b.0));
        if let Some((_, Some((card, answer)))) = latest {
            eprintln!("The owner answered {card}, the stop card of this line: {answer}");
        }
        return Ok(None);
    }
    let live = stops
        .into_iter()
        .find(|s| matches!(s.standing, Standing::Live));
    Ok(Some(RefusedLine {
        checkout,
        epochs,
        versions,
        refusals,
        live,
    }))
}

/// A writer files a stop card unless one is already live.
pub async fn check(new: New<'_>) -> Result<(), Error> {
    let Some(mut line) = count(&new).await? else {
        return Ok(());
    };
    let stop = match line.live {
        Some(StopCard { card, epoch, .. }) => Stop::Live {
            card,
            epoch,
            history: rows(&line.versions, None),
        },
        None => file(&new, &mut line).await,
    };
    Err(Error::LineStopped(Box::new(Stopped::Card(stop))))
}

/// An adjudicator has only the read and adjudicate tokens. The yield goes to the owner.
pub async fn check_replace(new: New<'_>) -> Result<(), Error> {
    if let Some(line) = count(&new).await? {
        return Err(Error::LineStopped(Box::new(Stopped::Escalate {
            history: line.history(new.epoch).await,
        })));
    }
    Ok(())
}

/// The line was refused twice.
#[derive(Debug)]
pub enum Stopped {
    Card(Stop),
    Escalate { history: String },
}

/// The line's stop card.
#[derive(Debug)]
pub enum Stop {
    /// Filed now, on `owner` in that epoch.
    Filed {
        card: String,
        epoch: Id,
        history: String,
    },
    /// Already waiting for the owner in that epoch: nothing filed.
    Live {
        card: String,
        epoch: Id,
        history: String,
    },
    /// Written but not filed: its text, and why.
    Unfiled {
        card: String,
        history: String,
        text: String,
        why: Box<Error>,
    },
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stop = match self {
            Self::Card(stop) => stop,
            Self::Escalate { history } => {
                return write!(
                    f,
                    "the card line's versions:\n{history}\nThis line has been refused twice. It is the owner's. Escalate the yield with `cm escalate`. No stop card was filed."
                );
            }
        };
        let (card, history) = match stop {
            Stop::Filed { card, history, .. }
            | Stop::Live { card, history, .. }
            | Stop::Unfiled { card, history, .. } => (card, history),
        };
        writeln!(f, "the card line's versions:\n{history}")?;
        write!(
            f,
            "This line has been refused twice. It is the owner's: nobody writes another version until the owner answers {card}."
        )?;
        match stop {
            Stop::Filed { card, epoch, .. } => {
                write!(f, "\nfiled {card} on owner in epoch {epoch}")?;
                answer_with(f, epoch, card)
            }
            Stop::Live { card, epoch, .. } => {
                write!(f, "\n{card} is already waiting: nothing filed")?;
                answer_with(f, epoch, card)
            }
            Stop::Unfiled {
                card, text, why, ..
            } => write!(
                f,
                "\ncould not file {card}: {why}\nits text, to file by hand:\n{text}"
            ),
        }
    }
}

/// How the operator records an answer the owner has already given to the stop card.
fn answer_with(f: &mut fmt::Formatter<'_>, epoch: &Id, card: &str) -> fmt::Result {
    write!(
        f,
        "\nIf the owner has already answered, the operator records it with: cm --epoch {epoch} answer --card {card} ship --commit <commit that holds the answer> --summary \"<the answer>\". Then register this version again."
    )
}

/// One epoch as read: its events and its board.
pub(crate) struct Epoch {
    pub(crate) name: Id,
    pub(crate) events: Vec<Logged>,
    pub(crate) board: Board,
}

/// Where an event stands in time: its epoch's sequence orders it within the epoch, and only
/// its time across epochs.
#[derive(Clone, Copy, Debug)]
struct Mark {
    epoch: usize,
    seq: u64,
    at: u64,
}

impl Mark {
    fn of(epoch: usize, row: &Logged) -> Self {
        Self {
            epoch,
            seq: row.seq,
            at: row.at,
        }
    }

    /// Whether this came after `other`: by sequence in one epoch; across two, by time, and
    /// an event in the same second counts as after.
    fn after(&self, other: &Self) -> bool {
        match self.epoch == other.epoch {
            true => self.seq > other.seq,
            false => self.at >= other.at,
        }
    }

    /// Time first, then sequence within one epoch.
    fn order(&self, other: &Self) -> Ordering {
        self.at
            .cmp(&other.at)
            .then(match self.epoch == other.epoch {
                true => self.seq.cmp(&other.seq),
                false => Ordering::Equal,
            })
    }
}

/// What an epoch is read for: a line's refusals, or a scan's landed cards.
#[derive(Clone, Copy)]
enum Purpose {
    Line,
    Scan,
}

/// Every epoch with a read token in the token folder, for `cm clobber scan`, all read with
/// `epoch`'s. One whose events were pruned has no landed cards left to find: it is named and
/// passed over, since it will never have them again.
pub(crate) async fn epochs(epoch: &Id) -> Result<Vec<Epoch>, Error> {
    let client = with(epoch, "read")?;
    let mut epochs = Vec::new();
    for name in tokens::readable()? {
        take(one(&client, &name, Purpose::Scan).await?, &mut epochs);
    }
    Ok(epochs)
}

/// Every epoch cm reads for a line: the command's, each with a read token in the token
/// folder, and the new card's folder and each folder beside it, whatever the new card's own
/// folder is called. One read token reads them all. A folder or token folder the API knows
/// no epoch by is not one; any other epoch that can't be read, or whose events were pruned,
/// stops the registration. A file at the checkout's root has no folder, and nothing beside.
async fn read(checkout: &Checkout, epoch: &Id) -> Result<Vec<Epoch>, Error> {
    let client = with(epoch, "read")?;
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut epochs = Vec::new();
    seen.insert(epoch.as_str().to_ascii_lowercase());
    match one(&client, epoch, Purpose::Line).await? {
        Some(own) => epochs.push(own),
        None => {
            return Err(unread(
                epoch,
                Purpose::Line,
                Error::Input("no such epoch".to_owned()),
            ));
        }
    }
    for name in tokens::readable()? {
        if seen.insert(name.as_str().to_ascii_lowercase()) {
            take(one(&client, &name, Purpose::Line).await?, &mut epochs);
        }
    }
    if checkout.folder.as_os_str().is_empty() {
        return Ok(epochs);
    }
    for name in beside(&checkout.root.join(&checkout.cards))? {
        if seen.insert(name.as_str().to_ascii_lowercase()) {
            take(one(&client, &name, Purpose::Line).await?, &mut epochs);
        }
    }
    Ok(epochs)
}

/// Keeps an epoch read, unless the API knows no such epoch.
fn take(read: Option<Epoch>, epochs: &mut Vec<Epoch>) {
    epochs.extend(read);
}

/// One epoch's events and board, read; `None` when the API knows no such epoch: a folder that
/// names none, or a token folder left over.
async fn one(client: &api::Client, name: &Id, purpose: Purpose) -> Result<Option<Epoch>, Error> {
    let events = match call!(client, list_events, name.as_str(), None, None) {
        Ok(events) => events.entries,
        Err(error) if no_such_epoch(&error) => return Ok(None),
        Err(error) => return Err(unread(name, purpose, error)),
    };
    if events.iter().any(|e| e.verb == VerbWord::Prune) {
        if matches!(purpose, Purpose::Scan) {
            eprintln!("cm: epoch {name}'s events were pruned, so none of its cards are scanned");
            return Ok(None);
        }
        return Err(unread(
            name,
            purpose,
            Error::Input("its events were pruned".to_owned()),
        ));
    }
    let board = call!(client, get_board, name.as_str(), None)
        .map_err(|error| unread(name, purpose, error))?;
    Ok(Some(Epoch {
        name: name.clone(),
        events,
        board,
    }))
}

fn unread(name: &Id, purpose: Purpose, why: Error) -> Error {
    let lost = match purpose {
        Purpose::Line => "this card line's refusals can't be counted",
        Purpose::Scan => "its landed cards can't be found",
    };
    Error::Input(format!("epoch {name} can't be read, so {lost}: {why}"))
}

/// Whether the API answered that it knows no such epoch.
pub(crate) fn no_such_epoch(error: &Error) -> bool {
    matches!(error, Error::Refused(Problem::Plain(p)) if p.code == ProblemPlainCode::NoSuchEpoch)
}

/// Each folder in `cards` whose name can name an epoch, in order.
fn beside(cards: &Path) -> Result<Vec<Id>, Error> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(cards).map_err(|e| Error::io(cards, e))? {
        let entry = entry.map_err(|e| Error::io(cards, e))?;
        let is_dir = entry.file_type().map_err(|e| Error::io(cards, e))?.is_dir();
        if let (true, Some(Ok(name))) = (is_dir, entry.file_name().to_str().map(str::parse)) {
            names.push(name);
        }
    }
    names.sort_by(|a: &Id, b: &Id| a.as_str().cmp(b.as_str()));
    Ok(names)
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
pub(crate) fn bug_subject(card: &str) -> Option<String> {
    subject(card, "bug")
}

/// The subject of `<card>~<name>~N`, a card cm made on `<card>`.
pub(crate) fn subject(card: &str, name: &str) -> Option<String> {
    let lower = card.to_ascii_lowercase();
    let (subject, n) = lower.rsplit_once(&format!("~{name}~"))?;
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

/// A card's create event.
struct Created {
    epoch: usize,
    card: String,
    /// Its lane now, as its epoch's board shows it, or as it was created.
    lane: String,
    mark: Mark,
    actor: String,
    parent: Option<String>,
    /// The revision its file was registered at: its reference and hash.
    file: types::Pin,
}

/// The cards the epochs' events created, in order.
fn created(epochs: &[Epoch]) -> Vec<Created> {
    let mut made = Vec::new();
    for (index, epoch) in epochs.iter().enumerate() {
        for row in &epoch.events {
            if let (Some(EventView::CreateView(event)), Some(Receipt::Created(receipt))) =
                (&row.event, &row.receipt)
            {
                let lane = epoch
                    .board
                    .cards
                    .iter()
                    .find(|l| same(&l.card, &receipt.card))
                    .map_or(&event.lane, |l| &l.lane);
                made.push(Created {
                    epoch: index,
                    card: receipt.card.clone(),
                    lane: lane.clone(),
                    mark: Mark::of(index, row),
                    actor: row.actor.clone(),
                    parent: event.parent.as_ref().map(|p| p.card.clone()),
                    file: event.file.clone(),
                });
            }
        }
    }
    made
}

/// The line: the stems of its versions' ids, and every card created in the epochs.
pub(crate) struct Line {
    stems: BTreeSet<String>,
    created: Vec<Created>,
}

impl Line {
    /// The line of `card`, and for a child, of the bug card's subject it is written under.
    /// A child under a bug card on a version joins the line, and the line of a version
    /// written as such a child joins too, until nothing more does. A bug card's subject joins
    /// only when it is a card the epochs created: a fault's bug card is on a lane.
    pub(crate) fn find(epochs: &[Epoch], card: &str, under: Option<&str>) -> Self {
        let created = created(epochs);
        let cards: BTreeSet<String> = created
            .iter()
            .map(|c| c.card.to_ascii_lowercase())
            .collect();
        let subject_of = |bug: &str| bug_subject(bug).filter(|s| cards.contains(s));
        let mut stems = BTreeSet::from([stem(card)]);
        if let Some(subject) = under.and_then(subject_of) {
            stems.insert(stem(&subject));
        }
        loop {
            let before = stems.len();
            for made in created.iter().filter(|c| !person(&c.lane)) {
                let Some(subject) = made.parent.as_deref().and_then(subject_of) else {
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

    /// Whether `card` is one of the line's versions, by its id.
    pub(crate) fn holds(&self, card: &str) -> bool {
        self.stems.contains(&stem(card))
    }

    /// Every version: each work card off the people's lanes whose stem is the line's, read.
    async fn versions(&self, token: &Id, epochs: &[Epoch]) -> Result<Vec<Version>, Error> {
        let client = with(token, "read")?;
        let mut versions = Vec::new();
        for made in self
            .created
            .iter()
            .filter(|c| !person(&c.lane) && self.stems.contains(&stem(&c.card)))
        {
            let epoch = &epochs[made.epoch];
            let view = read_card(&client, epoch, &made.card).await?;
            if person(&view.line.lane) {
                continue;
            }
            let mut refusals = Vec::new();
            for row in &epoch.events {
                let Some((gate, verdict, why)) = judged(row) else {
                    continue;
                };
                if !gate_of(gate, &made.card, None) {
                    continue;
                }
                let at = Mark::of(made.epoch, row);
                if gate_of(gate, &made.card, Some("pre")) && verdict == Some(VerdictWord::Fix) {
                    refusals.push(Refusal::Preflight {
                        at,
                        verdict: gate.to_owned(),
                        fizzle: why,
                    });
                }
                let on = |b: &&String| bug_subject(b).is_some_and(|s| same(&s, &made.card));
                for bug in row.opened.iter().filter(on) {
                    let seen = read_card(&client, epoch, bug).await?;
                    if let RoleView::BugView(role) = &seen.detail.role
                        && role.why == WhyWord::CapRounds
                    {
                        refusals.push(Refusal::RoundCap {
                            at,
                            verdict: gate.to_owned(),
                            bug: bug.clone(),
                        });
                    }
                }
            }
            let shipped = (view.line.state == StateWord::Shipped)
                .then(|| shipped_at(&epoch.events, made).unwrap_or_else(|| last(made, &view)));
            // Its current pin: the create event's, re-pinned since.
            let file = match &view.detail.role {
                RoleView::WorkView(role) => role.file.clone(),
                RoleView::PreflightView(_) | RoleView::AfterView(_) | RoleView::BugView(_) => {
                    made.file.clone()
                }
            };
            versions.push(Version {
                epoch: epoch.name.clone(),
                index: made.epoch,
                card: made.card.clone(),
                created: made.mark,
                actor: made.actor.clone(),
                file,
                refusals,
                ending: ending(&epoch.events, &made.card, view.line.state),
                shipped,
                open_bug: open_bug(&epoch.board, &made.card),
            });
        }
        versions.sort_by(|a, b| a.created.order(&b.created));
        Ok(versions)
    }

    /// Every stop card of the line: an `owner` card `<stem>-stopped` or `<stem>-stopped-<n>`
    /// whose file, the one at the commit it was registered at whose bytes hash to its
    /// registered hash, has the class `owner-question`, read. Its title is its writer's own.
    async fn stops(
        &self,
        token: &Id,
        epochs: &[Epoch],
        checkout: &mut Checkout,
    ) -> Result<Vec<StopCard>, Error> {
        let client = with(token, "read")?;
        let mut stops = Vec::new();
        for made in &self.created {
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
            let view = read_card(&client, epoch, &made.card).await?;
            if !same(&view.line.lane, "owner") {
                continue;
            }
            let header = checkout
                .pinned(&epoch.name, &made.card, &made.file)
                .and_then(|(_, body)| {
                    Header::read(&body.text).map_err(|why| Error::Input(format!("{why}")))
                })
                .map_err(|why| {
                    Error::Input(format!(
                        "can't tell whether {} in epoch {} is this line's stop card: {why}",
                        made.card, epoch.name
                    ))
                })?;
            let asks = |class: &String| class.eq_ignore_ascii_case("owner-question");
            if !header.classes.iter().any(asks) {
                continue;
            }
            let standing = match view.line.state {
                StateWord::Planned | StateWord::Working | StateWord::Submitted => Standing::Live,
                StateWord::Cancelled => Standing::Dropped,
                StateWord::Shipped => Standing::Answered {
                    at: last(made, &view),
                    answer: answer(&view),
                },
            };
            stops.push(StopCard {
                card: made.card.clone(),
                epoch: epoch.name.clone(),
                standing,
            });
        }
        Ok(stops)
    }
}

/// A card's view, read with its epoch and id named if it can't be.
async fn read_card(client: &api::Client, epoch: &Epoch, card: &str) -> Result<CardView, Error> {
    call!(client, get_card, epoch.name.as_str(), card).map_err(|why| {
        Error::Input(format!(
            "card {card} in epoch {} can't be read, so this card line's refusals can't be counted: {why}",
            epoch.name
        ))
    })
}

/// A gate's judgement in a row: the gate, its verdict, and its first `fizzle:` line. A
/// verdict, or a forced ship of the gate, which carries a verdict of its own and its reason.
pub(crate) fn judged(row: &Logged) -> Option<(&str, Option<VerdictWord>, String)> {
    match &row.event {
        Some(EventView::VerdictView(verdict)) => Some((
            verdict.card.as_str(),
            Some(verdict.verdict),
            fizzle(&verdict.findings),
        )),
        Some(EventView::ForceView(force)) => match &force.form {
            FormView::ShipForm(ship) => Some((
                force.card.as_str(),
                ship.verdict,
                format!("forced: {}", force.reason.lines().next().unwrap_or("")),
            )),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a person works the lane.
pub(crate) fn person(lane: &str) -> bool {
    PEOPLE.iter().any(|p| same(p, lane))
}

/// When a version shipped, by the event that shipped it: the last of an `accept` verdict on
/// one of its `~ship~N` gates, and a forced ship of it or of such a gate that gave no `fix`.
/// A ship gate's verdict names the gate alone, so the version's own history never holds it.
/// `None` when the epoch's events hold no such event.
fn shipped_at(events: &[Logged], made: &Created) -> Option<Mark> {
    events
        .iter()
        .filter(|row| match &row.event {
            Some(EventView::VerdictView(verdict)) => {
                verdict.verdict == VerdictWord::Accept
                    && gate_of(&verdict.card, &made.card, Some("ship"))
            }
            Some(EventView::ForceView(force)) => match &force.form {
                FormView::ShipForm(ship) => {
                    ship.verdict != Some(VerdictWord::Fix)
                        && (same(&force.card, &made.card)
                            || gate_of(&force.card, &made.card, Some("ship")))
                }
                _ => false,
            },
            _ => false,
        })
        .max_by_key(|row| row.seq)
        .map(|row| Mark::of(made.epoch, row))
}

/// Date a stop card's answer or a shipment missing from the epoch's events by the last
/// event in the card's history, falling back to creation. Anyone with a write token can
/// add a card note after shipment, so it cannot restart the refusal count.
fn last(made: &Created, view: &CardView) -> Mark {
    view.history
        .iter()
        .filter(|e| e.verb != VerbWord::CardNote)
        .max_by_key(|e| e.seq)
        .map_or(made.mark, |e| Mark::of(made.epoch, e))
}

/// The owner's answer as a shipped stop card's history holds it: the last note, or a
/// forced ship's reason, whichever came last.
fn answer(view: &CardView) -> String {
    let mut answer = view.detail.notes.last().map(|n| n.note.clone());
    let mut rows: Vec<&Logged> = view.history.iter().collect();
    rows.sort_by_key(|e| e.seq);
    for row in rows {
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

/// How a cancelled version ended, as the last event that ended it says: a bug card's
/// `replace`, which cancels it once it ships, or a cancel and its reason. Any other version
/// stands in its board state.
fn ending(events: &[Logged], card: &str, state: StateWord) -> Ending {
    if state != StateWord::Cancelled {
        return Ending::Stands(state);
    }
    let on = |bug: &str| bug_subject(bug).is_some_and(|s| same(&s, card));
    let mut rows: Vec<&Logged> = events.iter().collect();
    rows.sort_by_key(|e| e.seq);
    let mut ended = Ending::Stands(state);
    for row in rows {
        match (&row.event, &row.receipt) {
            (Some(EventView::SubmitView(submit)), _)
                if submit.result == Some(RemedyWord::Replace) && on(&submit.card) =>
            {
                ended = Ending::Replaced;
            }
            (Some(EventView::ForceView(force)), _) => match &force.form {
                FormView::ShipForm(ship)
                    if ship.result == Some(RemedyWord::Replace) && on(&force.card) =>
                {
                    ended = Ending::Replaced;
                }
                FormView::CancelForm(_) if same(&force.card, card) => {
                    ended = Ending::Cancelled(force.reason.clone());
                }
                _ => {}
            },
            (Some(EventView::CancelView(cancel)), Some(Receipt::Cancelled(receipt)))
                if receipt.cards.iter().any(|c| same(c, card)) =>
            {
                ended = Ending::Cancelled(cancel.reason.clone());
            }
            _ => {}
        }
    }
    ended
}

/// A live bug card on `card`, as its epoch's board shows it.
fn open_bug(board: &Board, card: &str) -> Option<String> {
    board
        .cards
        .iter()
        .find(|line| {
            line.subject.as_deref().is_some_and(|s| same(s, card))
                && bug_subject(&line.card).is_some_and(|s| same(&s, card))
        })
        .map(|line| line.card.clone())
}

/// One version of the line, as read.
struct Version {
    epoch: Id,
    index: usize,
    card: String,
    created: Mark,
    actor: String,
    /// The revision its file is pinned at now: its reference and hash.
    file: types::Pin,
    refusals: Vec<Refusal>,
    ending: Ending,
    /// When it shipped, if it did.
    shipped: Option<Mark>,
    open_bug: Option<String>,
}

/// A refusal of a version.
enum Refusal {
    /// A preflight's `fix`: its verdict card and the `fizzle:` line of its findings.
    Preflight {
        at: Mark,
        verdict: String,
        fizzle: String,
    },
    /// A review verdict that opened a bug card for the round cap.
    RoundCap {
        at: Mark,
        verdict: String,
        bug: String,
    },
}

impl Refusal {
    fn at(&self) -> &Mark {
        match self {
            Self::Preflight { at, .. } | Self::RoundCap { at, .. } => at,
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
    epoch: Id,
    standing: Standing,
}

enum Standing {
    /// Planned, working or submitted: waiting for the owner.
    Live,
    /// Shipped: answered, then, with what.
    Answered { at: Mark, answer: String },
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

/// What `cm card work` charges each version, by epoch and card, or why it can't be said.
type Costs = Result<BTreeMap<(usize, String), Charged>, Error>;

/// The versions' costs from the runs `cm card work` charges, every epoch's read with the
/// read token of `token`.
async fn costs(token: &Id, epochs: &[Epoch], versions: &[Version]) -> Costs {
    let mut costs = BTreeMap::new();
    for (index, epoch) in epochs.iter().enumerate() {
        let cards: Vec<&str> = versions
            .iter()
            .filter(|v| v.index == index)
            .map(|v| v.card.as_str())
            .collect();
        if cards.is_empty() {
            continue;
        }
        let charged = charged(
            token,
            &epoch.name,
            &epoch.board.cards,
            &epoch.events,
            &cards,
        );
        for (card, cost) in charged.await? {
            costs.insert((index, card), cost);
        }
    }
    Ok(costs)
}

/// A row per version, oldest first, priced from `costs` when given.
fn rows(versions: &[Version], costs: Option<&Costs>) -> String {
    let rows: Vec<String> = versions
        .iter()
        .map(|v| {
            let mut parts = vec![format!("registered {} by {}", utc(v.created.at), v.actor)];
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
            let key = (v.index, v.card.to_ascii_lowercase());
            match costs {
                None => {}
                Some(Err(why)) => parts.push(format!("unpriced ({why})")),
                Some(Ok(costs)) => parts.push(match costs.get(&key) {
                    Some(Charged {
                        runs,
                        cost_usd: Some(cost),
                    }) => match runs {
                        1 => format!("${cost:.2} over 1 run"),
                        runs => format!("${cost:.2} over {runs} runs"),
                    },
                    Some(Charged { cost_usd: None, .. }) | None => "unpriced".to_owned(),
                }),
            }
            format!("- {} (epoch {}): {}", v.card, v.epoch, parts.join("; "))
        })
        .collect();
    rows.join("\n")
}

/// The stop card's text, as the card `id` of `epoch`.
fn text(
    epoch: &Id,
    id: &str,
    stem: &str,
    repo: &str,
    refusals: usize,
    versions: &[Version],
    history: &str,
) -> String {
    let open_bug = versions
        .last()
        .and_then(|v| v.open_bug.as_deref())
        .map_or(String::new(), |bug| {
            format!(" Its newest version's bug card {bug} is open.")
        });
    format!(
        "+++\nname = {name}\ntitle = {title}\nclasses = [\"owner-question\"]\nrepo = {repo}\nrelies_on = []\n+++\n\n\
         The card line {stem} was refused {refusals} times and stops until the owner answers this card.{open_bug}\n\n\
         {history}\n\n\
         ## Outcome\n\nThe owner says what happens to the line: drop it, or what the next version must change.\n\n\
         ## Acceptance\n\nAn answer from the owner.\n",
        name = toml_string(&card_name(epoch, id)),
        title = toml_string(&format!(
            "The card line {stem} stopped after {refusals} refusals: what next?"
        )),
        repo = toml_string(repo),
    )
}

/// The `name` the API requires in the header of the file of `card` in `epoch`.
pub(crate) fn card_name(epoch: &Id, card: &str) -> String {
    format!("cmrn:{epoch}:card/{card}")
}

/// `text` as a TOML basic string.
fn toml_string(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

/// The checkout the new card's file is in: where the epochs' card folders are, and origin's
/// main, fetched once when a file there is read.
struct Checkout {
    root: PathBuf,
    /// The new file's folder, from the checkout's root; empty at the root.
    folder: PathBuf,
    /// The cards folder, from the checkout's root: the parent of the new file's folder.
    cards: PathBuf,
    tip: Option<Oid>,
}

impl Checkout {
    fn of(file: &Path) -> Result<Self, Error> {
        let (root, path) = git::locate(file)?;
        let folder = Path::new(&path)
            .parent()
            .unwrap_or(Path::new(""))
            .to_path_buf();
        let cards = folder.parent().unwrap_or(Path::new("")).to_path_buf();
        Ok(Self {
            root,
            folder,
            cards,
            tip: None,
        })
    }

    /// `<cards>/<epoch>/<card>.md` from the checkout's root.
    fn path(&self, epoch: &Id, card: &str) -> Result<String, Error> {
        utf8(self.cards.join(epoch.as_str()).join(format!("{card}.md")))
    }

    /// Origin's main, fetched on the first call.
    fn tip(&mut self) -> Result<Oid, Error> {
        match &self.tip {
            Some(tip) => Ok(tip.clone()),
            None => {
                let tip = git::main_tip(&self.root)?;
                self.tip = Some(tip.clone());
                Ok(tip)
            }
        }
    }

    /// A card's file at the commit its pin's reference (`…@<commit>`) names, main fetched
    /// first so a commit another checkout pushed is here, and its path: the first of
    /// `<cards>/<epoch>/<card>.md`, `<new file's folder>/<epoch>/<card>.md`,
    /// `<new file's folder>/<card>.md` and `<cards>/<card>.md` whose bytes hash to the pin's
    /// hash. Bytes that don't are not that card's.
    fn pinned(
        &mut self,
        epoch: &Id,
        card: &str,
        pin: &types::Pin,
    ) -> Result<(String, FileBody), Error> {
        self.tip()?;
        let name = format!("{card}.md");
        let mut paths: Vec<String> = Vec::new();
        for path in [
            self.path(epoch, card)?,
            utf8(self.folder.join(epoch.as_str()).join(&name))?,
            utf8(self.folder.join(&name))?,
            utf8(self.cards.join(&name))?,
        ] {
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        git::pinned(&self.root, pin, paths)
    }

    /// What origin's main holds at `path`, if anything.
    fn on_main(&mut self, path: &str) -> Result<Option<String>, Error> {
        let tip = self.tip()?;
        let listed = git::literal(
            &self.root,
            &["ls-tree", "--full-tree", tip.as_str(), "--", path],
        )?;
        match listed.is_empty() {
            true => Ok(None),
            false => Ok(Some(git::revision(&self.root, path, &tip)?.text)),
        }
    }
}

/// `path` as UTF-8.
fn utf8(path: PathBuf) -> Result<String, Error> {
    path.into_os_string()
        .into_string()
        .map_err(|path| Error::Input(format!("{} is not UTF-8", Path::new(&path).display())))
}

/// Writes the line's stop card and files it on `owner` in the epoch of its newest version,
/// with the plan token, its file beside the newest version's file at its current pin, so
/// whatever finds that version finds its stop card. Whatever stops the filing is said, with
/// the card's text.
async fn file(new: &New<'_>, line: &mut RefusedLine) -> Stop {
    let history = line.history(new.epoch).await;
    let versions = &line.versions;
    let checkout = &mut line.checkout;
    let (Some(oldest), Some(newest)) = (versions.first(), versions.last()) else {
        return Stop::Unfiled {
            card: "(none)".to_owned(),
            history,
            text: String::new(),
            why: Box::new(Error::Input("the line has no version".to_owned())),
        };
    };
    let stem = stem(&oldest.card);
    let found = checkout.pinned(&newest.epoch, &newest.card, &newest.file);
    // Where the newest version's file can't be found, nothing is filed: the folder only names
    // the card the text would be filed as.
    let folder = match &found {
        Ok((path, _)) => Path::new(path)
            .parent()
            .unwrap_or(Path::new(""))
            .to_path_buf(),
        Err(_) => checkout.cards.join(newest.epoch.as_str()),
    };
    let repo = found
        .and_then(|(_, body)| Header::read(&body.text).map_err(|why| Error::Input(why.to_string())))
        .and_then(|header| {
            header
                .repo
                .ok_or_else(|| Error::Input("its header names no repo".to_owned()))
        })
        .map_err(|why| {
            Error::Input(format!(
                "the newest version {}'s file, at its current pin, gives no repo: {why}",
                newest.card
            ))
        });
    let repo_name = repo.as_deref().unwrap_or("(unknown)").to_owned();
    let text = |id: &str| {
        text(
            &newest.epoch,
            id,
            &stem,
            &repo_name,
            line.refusals,
            versions,
            &history,
        )
    };
    let unfiled = |card: String, why: Error| Stop::Unfiled {
        history: history.clone(),
        text: text(&card),
        card,
        why: Box::new(why),
    };
    let (card, path) = match free_id(&stem, &folder, &line.epochs, checkout, text) {
        Ok(free) => free,
        Err(why) => return unfiled(format!("{stem}-stopped"), why),
    };
    if let Err(why) = repo {
        return unfiled(card, why);
    }
    match register(new, &path, &text(&card), checkout) {
        Ok(file) => match create(new, &newest.epoch, &card, file).await {
            Ok(()) => Stop::Filed {
                card,
                epoch: newest.epoch.clone(),
                history,
            },
            Err(why) => unfiled(card, why),
        },
        Err(why) => unfiled(card, why),
    }
}

/// The first of `<stem>-stopped`, `<stem>-stopped-2`, … that no epoch created and origin's
/// main holds no other file for in `folder`: one it holds as that id's own `text` is a retry of
/// the same filing. With its file's path.
fn free_id(
    stem: &str,
    folder: &Path,
    epochs: &[Epoch],
    checkout: &mut Checkout,
    text: impl Fn(&str) -> String,
) -> Result<(String, String), Error> {
    let taken: BTreeSet<String> = created(epochs)
        .into_iter()
        .map(|c| c.card.to_ascii_lowercase())
        .collect();
    for id in std::iter::once(format!("{stem}-stopped"))
        .chain((2u32..1000).map(|n| format!("{stem}-stopped-{n}")))
    {
        if taken.contains(&id) {
            continue;
        }
        let path = utf8(folder.join(format!("{id}.md")))?;
        match checkout.on_main(&path)? {
            None => return Ok((id, path)),
            Some(held) if held == text(&id) => return Ok((id, path)),
            Some(_) => {}
        }
    }
    Err(Error::Input(format!(
        "every id from {stem}-stopped to {stem}-stopped-999 is taken"
    )))
}

/// Puts the stop card's file alone on origin's main at `path`, without moving the checkout.
fn register(
    new: &New<'_>,
    path: &str,
    text: &str,
    checkout: &Checkout,
) -> Result<types::FileBody, Error> {
    // Without a plan token, nothing is pushed.
    with(new.epoch, "plan")?;
    git::put_on_main(&checkout.root, path, text)
}

/// Creates the stop card on `owner` with the plan token.
async fn create(new: &New<'_>, epoch: &Id, card: &str, file: types::FileBody) -> Result<(), Error> {
    let plan = with(new.epoch, "plan")?;
    let id: Id = card.parse().map_err(Error::Input)?;
    let body = types::CardBody {
        file,
        follows: None,
        lane: "owner".to_owned(),
    };
    call!(plan, create_card, epoch.as_str(), id.as_str(), &body)?;
    Ok(())
}

/// The last child put in front under this bug, across all its claims. Read the create
/// event so a later re-pin or a change in the child's standing cannot change the answer.
pub(crate) async fn front_commit(epoch: &Id, bug: &str) -> Result<Oid, Error> {
    let events = call!(
        with(epoch, "read")?,
        list_events,
        epoch.as_str(),
        None,
        None
    )?;
    let file = events
        .entries
        .iter()
        .rev()
        .find_map(|row| {
            let EventView::CreateView(created) = row.event.as_ref()? else {
                return None;
            };
            let parent = created.parent.as_ref()?;
            (parent.front && same(&parent.card, bug)).then_some(&created.file)
        })
        .ok_or_else(|| {
            Error::Input(format!(
                "replace needs a child registered with cm child --front under {bug}"
            ))
        })?;
    let (_, commit) = file
        .reference
        .rsplit_once('@')
        .ok_or_else(|| Error::BadReply {
            operation: "list_events",
            why: format!("the file pin {} names no commit", file.reference),
        })?;
    Oid::parse(commit).map_err(|why| Error::BadReply {
        operation: "list_events",
        why: format!(
            "the file pin {} has an invalid commit: {why}",
            file.reference
        ),
    })
}

/// The card a bare claim on `lane` holds, when it is a working bug card: found on the board
/// by its open claim. `None` when no working bug card on the lane holds it. A working bug
/// card on the lane whose view gives no claim id could be the one, so stop in that case.
pub async fn claimed_bug(epoch: &Id, lane: &Id, claim: &str) -> Result<Option<String>, Error> {
    let client = with(epoch, "read")?;
    let board = call!(client, get_board, epoch.as_str(), None)?;
    let mut unnamed = Vec::new();
    for line in board.cards.iter().filter(|l| {
        l.state == StateWord::Working
            && same(&l.lane, lane.as_str())
            && bug_subject(&l.card).is_some()
    }) {
        let view: CardView = call!(client, get_card, epoch.as_str(), &line.card)?;
        if let StateView::ClaimView(held) = &view.detail.standing {
            match held.claim.as_deref() {
                Some(id) if id == claim => return Ok(Some(line.card.clone())),
                Some(_) => {}
                None => unnamed.push(line.card.clone()),
            }
        }
    }
    match unnamed.is_empty() {
        true => Ok(None),
        false => Err(Error::Input(format!(
            "the API gives no claim id for the working bug card {} on {lane}, so cm can't tell whether claim {claim} holds it",
            unnamed.join(", ")
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{Mark, bug_subject, gate_of, stem};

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

    #[test]
    fn events_order_by_sequence_in_an_epoch_and_by_time_across() {
        let mark = |epoch, seq, at| Mark { epoch, seq, at };
        // One second, one epoch: the sequence decides.
        assert!(mark(0, 5, 10).after(&mark(0, 4, 10)));
        assert!(!mark(0, 4, 10).after(&mark(0, 5, 10)));
        // Two epochs: time decides, and the same second counts as after.
        assert!(mark(1, 1, 10).after(&mark(0, 9, 10)));
        assert!(!mark(1, 9, 9).after(&mark(0, 1, 10)));
    }
}
