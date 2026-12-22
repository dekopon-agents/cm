//! What `card create` reads before it pushes or registers anything: every live work card of
//! the new card's repository, in every lane of every epoch the card line's check reads. The
//! planned ones nobody has submitted are the writer's to answer, folding the new card into
//! them or saying why it goes alone; the rest are shown. cm shows them; the writer decides.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::Path;

use serde::Deserialize;

use super::call;
use crate::api::{
    self, Client,
    types::{self, StateWord},
};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::{self, Id};
use crate::line::{bug_subject, person};

/// Cards with one of these classes are never checked.
const NEVER: [&str; 2] = ["owner-question", "credential"];

/// A live work card of the new card's repository, or of a repository its file doesn't say.
#[derive(Debug)]
pub struct Neighbour {
    /// Its epoch, when it is not the command's.
    pub epoch: Option<Id>,
    pub card: String,
    pub lane: String,
    pub state: StateWord,
    /// Its pull requests so far.
    pub submissions: u32,
    pub file: Seen,
    /// The cards it waits on, as the board lists them, its bug cards included.
    pub waits_on: Vec<String>,
    pub kind: Kind,
}

/// Whether the writer answers a neighbour.
#[derive(Debug)]
pub enum Kind {
    /// Planned, never submitted, off the `owner` and `mac` lanes: folded or answered, with
    /// the facts that usually decide it.
    ToAnswer(Vec<Mark>),
    /// Working, submitted, planned with a pull request in flight, or on a person's lane.
    Shown,
}

impl Neighbour {
    /// How `--alone` names it: `<epoch>:<card>` outside the command's epoch.
    pub fn name(&self) -> String {
        match &self.epoch {
            Some(epoch) => format!("{epoch}:{}", self.card),
            None => self.card.clone(),
        }
    }
}

/// A fact about a card to answer that usually decides it.
#[derive(Debug)]
pub enum Mark {
    /// In an epoch that isn't the command's.
    Epoch(Id),
    /// On a lane that isn't the new card's.
    Lane(String),
    /// It waits on a bug card, so it sits until that is answered.
    Sits,
    /// `card first` seated it ahead of an older card.
    MovedAhead,
    /// A triage child, written under this card.
    Child(String),
    /// Its file adopts another card's branch.
    Takeover,
    /// These cards wait on it.
    ReliedOnBy(Vec<String>),
}

impl fmt::Display for Mark {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Epoch(epoch) => write!(f, "in epoch {epoch}"),
            Self::Lane(lane) => write!(f, "on lane {lane}"),
            Self::Sits => f.write_str("waits on a bug card (it sits)"),
            Self::MovedAhead => f.write_str("moved ahead by card first"),
            Self::Child(parent) => write!(f, "a triage child of {parent}"),
            Self::Takeover => f.write_str("a takeover"),
            Self::ReliedOnBy(cards) => write!(f, "relied on by {}", cards.join(", ")),
        }
    }
}

/// A neighbour's file at its pinned commit.
#[derive(Debug)]
pub enum Seen {
    /// Read, naming the new card's repository, with its title if it has one.
    Same { title: Option<String> },
    /// Not read: its repository is unknown, and it counts as a neighbour.
    Unknown(Unread),
}

/// Why a planned card's file could not be read at the commit its reference pins.
#[derive(Debug)]
pub enum Unread {
    /// Its file reference pins no commit.
    NoPin { reference: String, why: String },
    /// The commit holds no such file, or Git could not read it.
    File(Error),
    /// The file is there, with no header to read.
    Header(Unheaded),
}

impl fmt::Display for Unread {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoPin { reference, why } => {
                write!(f, "its file reference {reference} pins no commit: {why}")
            }
            Self::File(error) => write!(f, "{error}"),
            Self::Header(why) => write!(f, "{why}"),
        }
    }
}

/// Why a file's header could not be read.
#[derive(Debug)]
pub enum Unheaded {
    /// The file does not open with a `+++` line.
    Missing,
    /// No second `+++` line closes it.
    Unclosed,
    /// The TOML between them does not parse.
    Toml(toml::de::Error),
}

impl fmt::Display for Unheaded {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => f.write_str("it opens with no +++ header"),
            Self::Unclosed => f.write_str("its +++ header never closes"),
            Self::Toml(error) => write!(f, "its header: {}", error.message().trim()),
        }
    }
}

impl fmt::Display for Neighbour {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())?;
        if let Kind::ToAnswer(marks) = &self.kind {
            if !marks.is_empty() {
                let marks: Vec<String> = marks.iter().map(ToString::to_string).collect();
                write!(f, " ({})", marks.join("; "))?;
            }
        } else {
            let state = match self.state {
                StateWord::Planned if self.submissions > 0 => "planned, a pull request in flight",
                StateWord::Planned => "planned",
                StateWord::Working => "working",
                StateWord::Submitted => "submitted",
                StateWord::Shipped => "shipped",
                StateWord::Cancelled => "cancelled",
            };
            write!(f, " ({state}, on lane {})", self.lane)?;
        }
        match &self.file {
            Seen::Same { title } => write!(f, ": {}", title.as_deref().unwrap_or("(no title)"))?,
            Seen::Unknown(why) => write!(f, ": repository unknown ({why})")?,
        }
        match self.waits_on.is_empty() {
            true => Ok(()),
            false => write!(f, "; waits on {}", self.waits_on.join(" ")),
        }
    }
}

/// A card file's header, as far as the check reads it: the TOML between its opening `+++`
/// line and the next.
#[derive(Deserialize)]
pub(crate) struct Header {
    pub(crate) title: Option<String>,
    pub(crate) repo: Option<String>,
    #[serde(default)]
    pub(crate) classes: Vec<String>,
    #[serde(default)]
    relies_on: Vec<String>,
    adopt: Option<serde::de::IgnoredAny>,
}

/// The opening TOML header shared by cards and ideas.
pub(super) fn read_header<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, Unheaded> {
    toml::from_str(&text[header_range(text)?]).map_err(Unheaded::Toml)
}

/// Byte range of the TOML, so a move can leave the delimiters and body untouched.
pub(super) fn header_range(text: &str) -> Result<std::ops::Range<usize>, Unheaded> {
    let mut lines = text.split_inclusive('\n');
    let first = lines
        .next()
        .filter(|line| line.trim_end() == "+++")
        .ok_or(Unheaded::Missing)?;
    let mut end = first.len();
    for line in lines {
        if line.trim_end() == "+++" {
            return Ok(first.len()..end);
        }
        end += line.len();
    }
    Err(Unheaded::Unclosed)
}

impl Header {
    pub(crate) fn read(text: &str) -> Result<Self, Unheaded> {
        read_header(text)
    }

    fn never(&self) -> bool {
        self.classes
            .iter()
            .any(|c| NEVER.iter().any(|never| c.eq_ignore_ascii_case(never)))
    }

    /// Whether the two name one repository, as GitHub compares owner and name: without regard
    /// to ASCII case.
    fn same_repo(&self, other: &Self) -> bool {
        match (&self.repo, &other.repo) {
            (Some(one), Some(other)) => one.eq_ignore_ascii_case(other),
            (None, None) => true,
            (Some(_), None) | (None, Some(_)) => false,
        }
    }
}

/// A live work card as its board line, its view and its pinned file show it.
struct Live<'a> {
    epoch: &'a Id,
    line: &'a types::CardLine,
    view: types::CardView,
    /// When the commit its reference pins was made, read apart from its file.
    at: Result<i64, Unread>,
    /// Its file at that commit.
    file: Result<Header, Unread>,
}

/// Whether a board line is a gate or bug card, made on a subject (the board gives each one's
/// card or lane): it is never listed, and its subject is listed with what it waits on.
fn made(line: &types::CardLine) -> bool {
    line.subject.is_some() || line.subject_lane.is_some()
}

/// Whether a board line is a bug card: a lane's, or one made on a card and named for it.
fn bug(line: &types::CardLine) -> bool {
    line.subject_lane.is_some() || (line.subject.is_some() && bug_subject(&line.card).is_some())
}

/// The live cards beside `card`, a card to be registered on `lane` from `text`, the file at
/// `path` in the checkout at `root` (`file` as given): every work card, in every epoch the card
/// line's check reads (an epoch that can't be read stops it), whose state is planned, working
/// or submitted, and whose file, read at its pinned commit from `<cards folder>/<its
/// epoch>/<card>.md`, names the same repository or can't be read. The planned ones never
/// submitted, off the `owner` and `mac` lanes, are to answer: by `relies_on` in `text`, or
/// by `alone`. Ids, lanes and repositories are compared without regard to ASCII case, as the
/// API and GitHub compare them. Nothing beside a card of the `NEVER` classes, and nothing,
/// said on stderr, when `text` has no header to read its repository from; a header that is
/// there but can't be read is refused.
#[allow(clippy::too_many_arguments)]
pub async fn check(
    epoch: &Id,
    read: &Client,
    card: Id,
    lane: &Id,
    file: &Path,
    root: &Path,
    path: &str,
    text: &str,
    alone: &[Alone],
) -> Result<Check, Error> {
    let own = match Header::read(text) {
        Ok(own) => own,
        Err(Unheaded::Missing) => {
            // With no header there is no repository to compare: the check is skipped, saying why.
            eprintln!(
                "{path}: {}, so no card beside it was checked",
                Unheaded::Missing
            );
            return Ok(Check::answered(card, epoch, Vec::new(), Vec::new(), alone));
        }
        Err(why) => {
            return Err(Error::Input(format!(
                "{path}: {why}, so its repository can't be read: nothing was pushed or registered"
            )));
        }
    };
    if own.never() {
        return Ok(Check::answered(card, epoch, Vec::new(), Vec::new(), alone));
    }
    let boards = crate::line::boards(file, epoch).await?;
    // The cards folder: the folder above the new card's.
    let cards = Path::new(path)
        .parent()
        .and_then(Path::parent)
        .and_then(Path::to_str)
        .unwrap_or("");
    let mut live = Vec::new();
    // The bug cards of every board, by epoch and card.
    let mut bugs = HashSet::new();
    for (at, board) in &boards {
        for line in board.cards.iter().filter(|line| bug(line)) {
            bugs.insert(key(at.as_str(), &line.card));
        }
        for line in board.cards.iter().filter(|line| {
            matches!(
                line.state,
                StateWord::Planned | StateWord::Working | StateWord::Submitted
            ) && !made(line)
                && !(id::same(at.as_str(), epoch.as_str()) && id::same(&line.card, card.as_str()))
        }) {
            let view = call!(read, get_card, at.as_str(), line.card.as_str()).map_err(|why| {
                Error::Input(format!(
                    "card {} in epoch {at} can't be read, so the live cards beside the new one can't be listed: {why}",
                    line.card
                ))
            })?;
            let types::RoleView::WorkView(work) = &view.detail.role else {
                continue;
            };
            // The view is read after the board: a card that ended since is not listed.
            if matches!(view.line.state, StateWord::Shipped | StateWord::Cancelled) {
                continue;
            }
            let (committed, header) = pinned(root, cards, at, &line.card, &work.file.reference);
            live.push(Live {
                epoch: at,
                line,
                at: committed,
                file: header,
                view,
            });
        }
    }
    // The live work cards that rely on each card, by the epoch and card each one's pins name:
    // a card of one id in two epochs is two cards.
    let mut waiters: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for this in &live {
        let types::RoleView::WorkView(work) = &this.view.detail.role else {
            continue;
        };
        for pin in &work.relies_on {
            if let Some((on_epoch, on_card)) = card_pin(&pin.reference) {
                let name = match id::same(this.epoch.as_str(), epoch.as_str()) {
                    true => this.line.card.clone(),
                    false => format!("{}:{}", this.epoch, this.line.card),
                };
                waiters
                    .entry(key(on_epoch, on_card))
                    .or_default()
                    .push(name);
            }
        }
    }
    let planned = |this: &Live| this.view.line.state == StateWord::Planned;
    let moved_ahead = |this: &Live| {
        let Ok(at) = this.at else {
            return false;
        };
        let seat = &this.view.detail.seat;
        planned(this)
            && live.iter().any(|other| {
                let theirs = &other.view.detail.seat;
                planned(other)
                    && id::same(other.epoch.as_str(), this.epoch.as_str())
                    && id::same(&other.line.lane, &this.line.lane)
                    && matches!(other.at, Ok(older) if older < at)
                    && theirs.band == seat.band
                    && theirs.position > seat.position
            })
    };
    let kinds: Vec<Option<Kind>> = live
        .iter()
        .map(|this| {
            if matches!(&this.file, Ok(header) if !header.same_repo(&own)) {
                return None;
            }
            let line = this.line;
            if person(&line.lane) || !planned(this) || this.view.detail.submissions > 0 {
                return Some(Kind::Shown);
            }
            let mut marks = Vec::new();
            if !id::same(this.epoch.as_str(), epoch.as_str()) {
                marks.push(Mark::Epoch(this.epoch.clone()));
            }
            if !id::same(&line.lane, lane.as_str()) {
                marks.push(Mark::Lane(line.lane.clone()));
            }
            if line
                .waits_on
                .iter()
                .any(|w| bugs.contains(&key(this.epoch.as_str(), &w.card)))
            {
                marks.push(Mark::Sits);
            }
            if moved_ahead(this) {
                marks.push(Mark::MovedAhead);
            }
            if let Some(parent) = &line.parent {
                marks.push(Mark::Child(parent.clone()));
            }
            if matches!(&this.file, Ok(header) if header.adopt.is_some()) {
                marks.push(Mark::Takeover);
            }
            if let Some(by) = waiters.get(&key(this.epoch.as_str(), &line.card)) {
                marks.push(Mark::ReliedOnBy(by.clone()));
            }
            Some(Kind::ToAnswer(marks))
        })
        .collect();
    let (mut to_answer, mut shown) = (Vec::new(), Vec::new());
    for (this, kind) in live.into_iter().zip(kinds) {
        let Some(kind) = kind else {
            continue;
        };
        let neighbour = Neighbour {
            epoch: (!id::same(this.epoch.as_str(), epoch.as_str())).then(|| this.epoch.clone()),
            card: this.line.card.clone(),
            lane: this.line.lane.clone(),
            state: this.view.line.state,
            submissions: this.view.detail.submissions,
            file: match this.file {
                Ok(header) => Seen::Same {
                    title: header.title,
                },
                Err(why) => Seen::Unknown(why),
            },
            waits_on: this.line.waits_on.iter().map(|w| w.card.clone()).collect(),
            kind,
        };
        match neighbour.kind {
            Kind::ToAnswer(_) => to_answer.push(neighbour),
            Kind::Shown => shown.push(neighbour),
        }
    }
    let relied: HashSet<(String, String)> = own
        .relies_on
        .iter()
        .map(|entry| relied_on(entry, epoch))
        .map(|(epoch, card)| key(epoch, card))
        .collect();
    let answers = to_answer
        .into_iter()
        .map(|n| {
            let at = n.epoch.as_ref().unwrap_or(epoch);
            let by_header = relied.contains(&key(at.as_str(), &n.card));
            let answer = by_header.then_some(Answer::ReliedOn);
            (n, answer)
        })
        .collect();
    Ok(Check::answered(card, epoch, answers, shown, alone))
}

/// How a card to answer was answered.
#[derive(Debug)]
pub enum Answer {
    /// The new card names it in `relies_on`.
    ReliedOn,
    /// `--alone` gave why the new card goes alone beside it.
    Alone(String),
    /// Relied on, and `--alone` gave a why as well.
    ReliedOnAlone(String),
}

impl fmt::Display for Answer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReliedOn => f.write_str("relied on"),
            Self::Alone(why) => write!(f, "alone: {why}"),
            Self::ReliedOnAlone(why) => write!(f, "relied on; alone: {why}"),
        }
    }
}

/// A card `--alone` named that is not one card to answer.
#[derive(Debug)]
pub enum Misnamed {
    /// No card to answer has that name.
    Unknown(Named),
    /// Cards to answer in these epochs, none the command's, have that id.
    Ambiguous { named: Named, epochs: Vec<String> },
}

impl fmt::Display for Misnamed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unknown(named) => write!(
                f,
                "--alone names {named}, which is not a planned, never-submitted card listed to answer"
            ),
            Self::Ambiguous { named, epochs } => write!(
                f,
                "--alone names {named}, a card to answer in epochs {}: name each as <epoch>:{named}",
                epochs.join(" and ")
            ),
        }
    }
}

/// What the check found beside a new card: the cards to answer, each with its answer if it
/// has one; the cards shown for information; and the names `--alone` gave that it could not take.
#[derive(Debug)]
pub struct Check {
    pub card: Id,
    pub to_answer: Vec<(Neighbour, Option<Answer>)>,
    pub shown: Vec<Neighbour>,
    pub misnamed: Vec<Misnamed>,
}

impl Check {
    /// `to_answer` with each `--alone` answer taken in, in the command's `epoch`.
    fn answered(
        card: Id,
        epoch: &Id,
        mut to_answer: Vec<(Neighbour, Option<Answer>)>,
        shown: Vec<Neighbour>,
        alone: &[Alone],
    ) -> Self {
        let mut misnamed = Vec::new();
        for given in alone {
            for named in &given.cards {
                let at = |n: &Neighbour| n.epoch.clone().unwrap_or_else(|| epoch.clone());
                let matching: Vec<usize> = to_answer
                    .iter()
                    .enumerate()
                    .filter(|(_, (n, _))| {
                        id::same(&n.card, named.card.as_str())
                            && named
                                .epoch
                                .as_ref()
                                .is_none_or(|e| id::same(at(n).as_str(), e.as_str()))
                    })
                    .map(|(i, _)| i)
                    .collect();
                // A bare id names the card of the command's epoch first.
                let own = matching
                    .iter()
                    .copied()
                    .find(|&i| to_answer[i].0.epoch.is_none());
                let index = match (own, matching.as_slice()) {
                    (Some(i), _) | (None, &[i]) => i,
                    (None, []) => {
                        misnamed.push(Misnamed::Unknown(named.clone()));
                        continue;
                    }
                    (None, many) => {
                        let epochs = many.iter().map(|&i| at(&to_answer[i].0).to_string());
                        misnamed.push(Misnamed::Ambiguous {
                            named: named.clone(),
                            epochs: epochs.collect(),
                        });
                        continue;
                    }
                };
                let answer = &mut to_answer[index].1;
                *answer = Some(match answer.take() {
                    Some(Answer::Alone(earlier)) => {
                        Answer::Alone(format!("{earlier}; {}", given.why))
                    }
                    Some(Answer::ReliedOnAlone(earlier)) => {
                        Answer::ReliedOnAlone(format!("{earlier}; {}", given.why))
                    }
                    Some(Answer::ReliedOn) => Answer::ReliedOnAlone(given.why.clone()),
                    None => Answer::Alone(given.why.clone()),
                });
            }
        }
        Self {
            card,
            to_answer,
            shown,
            misnamed,
        }
    }

    /// The cards to answer that have no answer.
    pub fn unanswered(&self) -> Vec<String> {
        self.to_answer
            .iter()
            .filter(|(_, answer)| answer.is_none())
            .map(|(n, _)| n.name())
            .collect()
    }

    /// Whether the registration stops: a card unanswered, or an `--alone` that names none.
    pub fn stops(&self) -> bool {
        !self.misnamed.is_empty() || !self.unanswered().is_empty()
    }

    /// The body of the commit cm makes: each card to answer with its answer, and the ids of
    /// the cards shown; none when nothing was beside the new card.
    pub fn note(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.to_answer.is_empty() {
            let rows: Vec<String> = self
                .to_answer
                .iter()
                .map(|(n, answer)| match answer {
                    Some(answer) => format!("{}: {answer}", n.name()),
                    None => format!("{}: unanswered", n.name()),
                })
                .collect();
            parts.push(format!(
                "Registered beside these planned cards:\n{}",
                rows.join("\n")
            ));
        }
        if !self.shown.is_empty() {
            let ids: Vec<String> = self.shown.iter().map(Neighbour::name).collect();
            parts.push(format!("Live beside it: {}", ids.join(", ")));
        }
        (!parts.is_empty()).then(|| parts.join("\n\n"))
    }

    /// What a registration that goes ahead says before it pushes or registers anything: both
    /// groups in full, as a stop lists them; none when nothing is beside the new card.
    pub fn listing(&self) -> Option<String> {
        if self.to_answer.is_empty() && self.shown.is_empty() {
            return None;
        }
        let listing = format!(
            "{} goes ahead beside these live cards of its repository:\n{}",
            self.card,
            Groups(self)
        );
        Some(listing.trim_end().to_owned())
    }
}

/// Both groups of a check: each card to answer with its marks and answer, then each card shown.
struct Groups<'a>(&'a Check);

impl fmt::Display for Groups<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self(check) = self;
        if !check.to_answer.is_empty() {
            writeln!(f, "To answer, planned and never submitted:")?;
            for (neighbour, answer) in &check.to_answer {
                match answer {
                    Some(answer) => writeln!(f, "  {neighbour}\n    answered: {answer}")?,
                    None => writeln!(f, "  {neighbour}")?,
                }
            }
        }
        if !check.shown.is_empty() {
            writeln!(f, "For information, nothing to answer:")?;
            for neighbour in &check.shown {
                writeln!(f, "  {neighbour}")?;
            }
        }
        Ok(())
    }
}

impl fmt::Display for Check {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} was not registered, and nothing was pushed: these live cards of its repository are beside it",
            self.card
        )?;
        write!(f, "{}", Groups(self))?;
        for misnamed in &self.misnamed {
            writeln!(f, "{misnamed}")?;
        }
        let unanswered = self.unanswered();
        if !unanswered.is_empty() {
            writeln!(f, "Unanswered: {}", unanswered.join(", "))?;
        }
        write!(
            f,
            "Two ways on, for each card to answer:\n  1. Fold: write one file that declares the parts, its body opening with `A declared combo of <N> parts.`, each part with its own outcome and acceptance; cancel each folded card with `cm card cancel --card <id> --dependents keep --reason \"folded into <new id>\"`; register the combo."
        )?;
        // A card of another epoch is cancelled in its epoch, by its bare id.
        for (n, _) in self.to_answer.iter().filter(|(_, a)| a.is_none()) {
            if let Some(at) = &n.epoch {
                write!(
                    f,
                    "\n     {}: `cm --epoch {at} card cancel --card {} --dependents keep --reason \"folded into <new id>\"`",
                    n.name(),
                    n.card
                )?;
            }
        }
        write!(
            f,
            "\n  2. Register this card beside it: run the same command with --alone <id>=\"<why>\" for each, or --alone <id>,<id>=\"<why>\" for several with one reason. A card the new card names in relies_on needs none."
        )
    }
}

/// A card `--alone` names: `<card>`, or `<epoch>:<card>`.
#[derive(Clone, Debug)]
pub struct Named {
    pub epoch: Option<Id>,
    pub card: Id,
}

impl fmt::Display for Named {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.epoch {
            Some(epoch) => write!(f, "{epoch}:{}", self.card),
            None => write!(f, "{}", self.card),
        }
    }
}

/// One `--alone`: the cards it answers and why the new card goes alone beside them.
#[derive(Clone, Debug)]
pub struct Alone {
    pub cards: Vec<Named>,
    pub why: String,
}

/// `--alone <id>[,<id>…]="<why>"`: refused without an id, or with a blank why.
pub fn alone(text: &str) -> Result<Alone, String> {
    let bare = || {
        "name each card it goes alone beside: --alone <id>=\"<why>\", or --alone <id>,<id>=\"<why>\" for several with one reason".to_owned()
    };
    let (ids, why) = text.split_once('=').ok_or_else(bare)?;
    let cards = ids
        .split(',')
        .map(|one| {
            let one = one.trim();
            let (epoch, card) = match one.split_once(':') {
                Some((epoch, card)) => (Some(epoch.parse::<Id>()?), card),
                None => (None, one),
            };
            Ok(Named {
                epoch,
                card: card.parse()?,
            })
        })
        .collect::<Result<Vec<Named>, String>>()
        .map_err(|why| format!("{}: {why}", bare()))?;
    match why.trim().is_empty() {
        true => Err(format!("say why the card goes alone beside {}", ids.trim())),
        false => Ok(Alone {
            cards,
            why: why.to_owned(),
        }),
    }
}

/// The time of the commit `reference` (`…@<commit>`) pins, and the file
/// `<cards>/<epoch>/<card>.md` at it, each read apart in the checkout at `root`, or why it
/// could not be.
fn pinned(
    root: &Path,
    cards: &str,
    epoch: &Id,
    card: &str,
    reference: &str,
) -> (Result<i64, Unread>, Result<Header, Unread>) {
    let commit = match reference.rsplit_once('@') {
        None => Err("it has no @".to_owned()),
        Some((_, commit)) => Oid::parse(commit),
    };
    let commit = match commit {
        Ok(commit) => commit,
        Err(why) => {
            let unpinned = || Unread::NoPin {
                reference: reference.to_owned(),
                why: why.clone(),
            };
            return (Err(unpinned()), Err(unpinned()));
        }
    };
    let path = match cards {
        "" => format!("{epoch}/{card}.md"),
        cards => format!("{cards}/{epoch}/{card}.md"),
    };
    let at = git::committed_at(root, &commit).map_err(Unread::File);
    let file = git::revision(root, &path, &commit)
        .map_err(Unread::File)
        .and_then(|file| Header::read(&file.text).map_err(Unread::Header));
    (at, file)
}

/// The epoch and card a header's `relies_on` entry names: `cmrn:<epoch>:card/<card>@<commit>`,
/// with or without its commit; or `card/<card>` or the card's id alone, in the new card's
/// `epoch`.
fn relied_on<'a>(entry: &'a str, epoch: &'a Id) -> (&'a str, &'a str) {
    card_pin(entry).unwrap_or_else(|| {
        let card = entry.strip_prefix("card/").unwrap_or(entry);
        (
            epoch.as_str(),
            card.split_once('@').map_or(card, |(card, _)| card),
        )
    })
}

/// The epoch and card a reference names, `cmrn:<epoch>:card/<card>`, with or without its
/// `@<commit>`; none when it names no card.
pub(super) fn card_pin(reference: &str) -> Option<(&str, &str)> {
    let (in_epoch, card) = reference.strip_prefix("cmrn:")?.split_once(":card/")?;
    Some((
        in_epoch,
        card.split_once('@').map_or(card, |(card, _)| card),
    ))
}

/// A card's epoch and id, compared without regard to ASCII case.
fn key(epoch: &str, card: &str) -> (String, String) {
    (epoch.to_ascii_lowercase(), card.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::{Header, Unheaded, relied_on};
    use crate::id::Id;

    #[test]
    fn a_header_is_the_toml_between_its_plus_lines() {
        let header = Header::read(
            "+++\ntitle = \"T\"\nrepo = \"o/r\"\nclasses = [\"Credential\"]\nadopt = \"x\"\n+++\nbody\n+++\n",
        )
        .unwrap();
        assert_eq!(header.title.as_deref(), Some("T"));
        assert_eq!(header.repo.as_deref(), Some("o/r"));
        assert!(header.never() && header.adopt.is_some());
        assert!(matches!(Header::read("one\n"), Err(Unheaded::Missing)));
        assert!(matches!(
            Header::read("+++\ntitle = \"T\"\n"),
            Err(Unheaded::Unclosed)
        ));
        assert!(matches!(
            Header::read("+++\ntitle = \n+++\n"),
            Err(Unheaded::Toml(_))
        ));
    }

    #[test]
    fn repositories_compare_without_case() {
        let read = |repo: &str| Header::read(&format!("+++\nrepo = \"{repo}\"\n+++\n")).unwrap();
        assert!(read("Owner/Repo").same_repo(&read("owner/repo")));
        assert!(!read("owner/repo").same_repo(&read("owner/other")));
    }

    #[test]
    fn a_relied_on_entry_names_its_card_in_its_epoch() {
        let demo: Id = "demo".parse().unwrap();
        assert_eq!(
            relied_on("cmrn:demo:card/card-7@0123", &demo),
            ("demo", "card-7")
        );
        assert_eq!(
            relied_on("cmrn:DEMO:card/card-7", &demo),
            ("DEMO", "card-7")
        );
        assert_eq!(relied_on("card/card-7", &demo), ("demo", "card-7"));
        assert_eq!(relied_on("card-7", &demo), ("demo", "card-7"));
        assert_eq!(
            relied_on("cmrn:prior:card/card-7@0123", &demo),
            ("prior", "card-7")
        );
    }
}
