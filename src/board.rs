//! `cm board --web`: every epoch with a read token, counted here and drawn by a page.
//! The board lists live cards only, so a finished card is found among those the events
//! opened, and `get_card` says once how it ended.

pub mod serve;

use std::collections::BTreeMap;
use std::time::Duration;

use serde::Serialize;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout, timeout_at};

use crate::api::{
    self,
    types::{Board, CardLine, CardView, Events, PageWord, StateWord, VerbWord, Wait},
};
use crate::error::Error;
use crate::id::{Id, same};
use crate::plan::{call, view, with};
use crate::tokens;

/// The lanes where a card waits for a person, shown first.
pub(crate) const PEOPLE: [&str; 2] = ["owner", "mac"];
/// How long a refresh waits for one epoch, so a slow one doesn't hold up the others.
const PATIENCE: Duration = Duration::from_secs(20);
/// How long a refresh keeps starting reads of finished cards. A first read of a large epoch
/// takes several refreshes, and the page shows what is known meanwhile.
const CATCH_UP: Duration = Duration::from_secs(5);
/// How many finished cards are read at once.
const AT_ONCE: usize = 8;

/// What the page draws.
#[derive(Serialize)]
pub struct Answer {
    epochs: Vec<Section>,
    /// Why the token folder could not be listed: the epochs are those last found in it.
    problem: Option<String>,
    /// Finished cards are still being read, and this refresh read some: ask again at once.
    again: bool,
}

#[derive(Serialize)]
struct Section {
    epoch: String,
    /// Why the epoch could not be read just now: `last` is then an earlier answer.
    problem: Option<String>,
    last: Option<Seen>,
}

#[derive(Clone, Serialize)]
struct Seen {
    /// Seconds since 1970.
    at: u64,
    /// The cards people asked for.
    asked: Tally,
    /// The gate and bug cards cm made.
    made: Tally,
    /// Finished cards `get_card` has not been read for yet, so in neither tally.
    unread: usize,
    /// Why one of them could not be read.
    unread_problem: Option<String>,
    lanes: Vec<Lane>,
}

#[derive(Clone, Default, Serialize)]
struct Tally {
    shipped: usize,
    cancelled: usize,
    under_way: usize,
    waiting: usize,
}

impl Tally {
    fn add(&mut self, state: StateWord) {
        *match state {
            StateWord::Shipped => &mut self.shipped,
            StateWord::Cancelled => &mut self.cancelled,
            StateWord::Working | StateWord::Submitted => &mut self.under_way,
            StateWord::Planned => &mut self.waiting,
        } += 1;
    }
}

#[derive(Clone, Serialize)]
struct Lane {
    lane: String,
    paused: bool,
    /// Cards cm made that belong to the lane itself, such as its bug card, and on a person's
    /// lane every one that waits there.
    made: Vec<Card>,
    cards: Vec<Work>,
    /// How many more cards cm made are on this lane and shown with the card they belong to.
    elsewhere: usize,
}

#[derive(Clone, Serialize)]
struct Work {
    #[serde(flatten)]
    card: Card,
    made: Vec<Card>,
}

#[derive(Clone, Serialize)]
struct Card {
    card: String,
    lane: String,
    state: StateWord,
    /// The card or lane a card cm made belongs to.
    of: Option<String>,
    waits_on: Vec<Wait>,
    #[serde(skip_serializing_if = "Option::is_none")]
    machine_wait: Option<String>,
}

impl Card {
    fn new(line: &CardLine, waits: &MachineWaits) -> Self {
        Self {
            card: line.card.clone(),
            lane: line.lane.clone(),
            state: line.state,
            of: line.subject.clone().or(line.subject_lane.clone()),
            waits_on: line.waits_on.clone(),
            machine_wait: waits.get(&key(&line.card)).cloned(),
        }
    }
}

/// Whether people asked for a card. The API says so: a `~` in a name does not, since a child
/// card's name has one too.
fn asked(line: &CardLine) -> bool {
    line.subject.is_none() && line.subject_lane.is_none()
}

/// An id as a key: the API compares ids without regard to ASCII case.
fn key(id: &str) -> String {
    id.to_ascii_lowercase()
}

struct Ended {
    asked: bool,
    state: StateWord,
}

/// What is kept of an epoch between refreshes.
#[derive(Default)]
struct Epoch {
    /// The lineage of the events read, and the last one's number.
    read_to: Option<(String, u64)>,
    opened: BTreeMap<String, Id>,
    ended: BTreeMap<String, Ended>,
    last: Option<Seen>,
}

impl Epoch {
    /// Adds what the events opened. A restore starts a new lineage, and nothing read under
    /// the old one is kept.
    fn take(&mut self, events: &Events) -> Result<(), Error> {
        if events.entries.iter().any(|e| e.verb == VerbWord::Prune) {
            return Err(Error::Input(
                "its event history has been pruned, so its cards can't be counted".to_owned(),
            ));
        }
        let mut opened = BTreeMap::new();
        for name in events.entries.iter().flat_map(|e| &e.opened) {
            let id = name.parse().map_err(|why| Error::BadReply {
                operation: "list_events",
                why,
            })?;
            opened.insert(key(name), id);
        }
        let read_to = self.read_to.take();
        if read_to.as_ref().is_some_and(|(l, _)| *l != events.lineage) {
            self.ended.clear();
        }
        if events.page == PageWord::All {
            self.opened.clear();
        }
        self.opened.append(&mut opened);
        let last = events.entries.iter().map(|e| e.seq).max();
        self.read_to = last
            .map(|seq| (events.lineage.clone(), seq))
            .or(read_to.filter(|(l, _)| *l == events.lineage));
        Ok(())
    }

    /// The finished cards not read yet: opened, and neither live on the board nor known.
    fn unread<'a>(&'a self, board: &Board) -> impl Iterator<Item = &'a Id> {
        let live: Vec<String> = board.cards.iter().map(|c| key(&c.card)).collect();
        self.opened
            .iter()
            .filter(move |(key, _)| !live.contains(key) && !self.ended.contains_key(*key))
            .map(|(_, id)| id)
    }

    /// Keeps how a card ended. One read in another lineage, or live after all, is read again
    /// at the next refresh.
    fn end(&mut self, card: &Id, seen: &CardView) -> bool {
        let state = seen.line.state;
        let finished = matches!(state, StateWord::Shipped | StateWord::Cancelled)
            && (self.read_to.as_ref()).is_some_and(|(lineage, _)| *lineage == seen.lineage);
        if finished {
            let asked = asked(&seen.line);
            self.ended
                .insert(key(card.as_str()), Ended { asked, state });
        }
        finished
    }

    fn see(&mut self, board: &Board, waits: &MachineWaits, unread_problem: Option<String>) {
        let (mut work, mut made) = (Tally::default(), Tally::default());
        let live = board.cards.iter().map(|c| (asked(c), c.state));
        for (asked, state) in live.chain(self.ended.values().map(|e| (e.asked, e.state))) {
            match asked {
                true => work.add(state),
                false => made.add(state),
            }
        }
        self.last = Some(Seen {
            at: tokens::now(),
            asked: work,
            made,
            unread: self.unread(board).count(),
            unread_problem,
            lanes: lanes(board, waits),
        });
    }
}

/// The card or lane a card cm made is shown under.
enum Home<'a> {
    Card(&'a CardLine),
    Lane(&'a str),
}

/// Follows a gate or bug to the live card it is for, through a gate's own bug card. One whose
/// subject has finished stays on its own lane.
fn home<'a>(board: &'a Board, made: &'a CardLine) -> Home<'a> {
    let mut line = made;
    // No chain is longer than the board.
    for _ in &board.cards {
        let Some(subject) = &line.subject else { break };
        match board.cards.iter().find(|c| same(&c.card, subject)) {
            Some(next) => line = next,
            None => break,
        }
    }
    match &line.subject_lane {
        Some(lane) => Home::Lane(lane),
        None if asked(line) => Home::Card(line),
        None => Home::Lane(&made.lane),
    }
}

/// The lanes with their cards, the people's first and then in the table's order.
fn lanes(board: &Board, waits: &MachineWaits) -> Vec<Lane> {
    let (work, made): (Vec<_>, Vec<_>) = board.cards.iter().partition(|c| asked(c));
    let made: Vec<_> = made.into_iter().map(|c| (c, home(board, c))).collect();
    let mut lanes: Vec<Lane> = Vec::new();
    for line in &board.lanes {
        let (name, person) = (&line.lane, person(&line.lane).is_some());
        let on = |lane: &str| same(lane, name);
        let shown = |(card, home): &&(&CardLine, Home)| match home {
            Home::Card(work) => person && on(&card.lane) && !on(&work.lane),
            Home::Lane(lane) => on(lane) || person && on(&card.lane),
        };
        let own: Vec<Card> = made
            .iter()
            .filter(shown)
            .map(|(c, _)| Card::new(c, waits))
            .collect();
        let here = made.iter().filter(|(card, _)| on(&card.lane)).count();
        let cards: Vec<Work> = work
            .iter()
            .filter(|card| on(&card.lane))
            .map(|card| Work {
                card: Card::new(card, waits),
                made: made
                    .iter()
                    .filter(
                        |(_, home)| matches!(home, Home::Card(of) if same(&of.card, &card.card)),
                    )
                    .map(|(made, _)| Card::new(made, waits))
                    .collect(),
            })
            .collect();
        lanes.push(Lane {
            lane: name.clone(),
            paused: line.paused,
            elsewhere: here - own.iter().filter(|card| on(&card.lane)).count(),
            made: own,
            cards,
        });
    }
    lanes.sort_by_key(|lane| person(&lane.lane).unwrap_or(PEOPLE.len()));
    lanes
}

/// A person's lane, by its place among [`PEOPLE`].
fn person(lane: &str) -> Option<usize> {
    PEOPLE.iter().position(|person| same(person, lane))
}

/// The epochs as last read.
#[derive(Default)]
struct Boards(BTreeMap<String, Epoch>);

impl Boards {
    /// Reads every epoch again: what its events opened since, its board, then the finished
    /// cards not read before. One that can't be read keeps its last answer. Dropping this
    /// part way, as when the page is closed, keeps what was read.
    async fn refresh(&mut self) -> Answer {
        let problem = match tokens::readable() {
            Ok(epochs) => {
                self.0
                    .retain(|name, _| epochs.iter().any(|e| e.as_str() == name));
                for epoch in epochs {
                    self.0.entry(epoch.into()).or_default();
                }
                None
            }
            Err(error) => Some(error.to_string()),
        };

        // The events come first: a card opened between the two reads is then one the next
        // refresh finds, and never one that looks finished.
        let mut reads = JoinSet::new();
        for (name, epoch) in &self.0 {
            let (name, read_to) = (name.clone(), epoch.read_to.clone());
            reads.spawn(async move {
                let read = timeout(PATIENCE, read(&name, read_to)).await;
                let late = |_| Error::Unreachable(format!("{}s passed", PATIENCE.as_secs()));
                (name, read.map_err(late).and_then(|read| read))
            });
        }
        let mut boards = BTreeMap::new();
        let mut problems = BTreeMap::new();
        while let Some(read) = reads.join_next().await {
            let (name, read) = match read {
                Ok(read) => read,
                Err(error) => {
                    eprintln!("cm board: reading an epoch: {error}");
                    continue;
                }
            };
            let Some(epoch) = self.0.get_mut(&name) else {
                continue;
            };
            match read.and_then(|(events, board, live)| epoch.take(&events).map(|()| (board, live)))
            {
                Ok((board, live)) => {
                    boards.insert(name, (board, live));
                }
                Err(error) => {
                    problems.insert(name, error.to_string());
                }
            }
        }

        let (read_some, mut unread) = self.catch_up(&boards).await;
        let mut again = false;
        for (name, (board, waits)) in &boards {
            if let Some(epoch) = self.0.get_mut(name) {
                epoch.see(board, waits, unread.remove(name));
                again |= read_some && epoch.unread(board).next().is_some();
            }
        }
        let section = |(name, epoch): (&String, &Epoch)| Section {
            epoch: name.clone(),
            problem: problems.remove(name),
            last: epoch.last.clone(),
        };
        let mut epochs: Vec<Section> = self.0.iter().map(section).collect();
        // Epochs with work left come first, and those never read last.
        epochs.sort_by_key(|section| match &section.last {
            Some(seen) if seen.asked.under_way + seen.asked.waiting > 0 => 0,
            Some(_) => 1,
            None => 2,
        });
        Answer {
            epochs,
            problem,
            again,
        }
    }

    /// Reads how finished cards ended, a few at a time, for as long as [`CATCH_UP`]. Returns
    /// whether it read any, and why an epoch's could not be.
    async fn catch_up(
        &mut self,
        boards: &BTreeMap<String, (Board, MachineWaits)>,
    ) -> (bool, BTreeMap<String, String>) {
        let mut queue: Vec<(String, Id)> = Vec::new();
        for (name, (board, _)) in boards {
            if let Some(epoch) = self.0.get(name) {
                queue.extend(epoch.unread(board).map(|card| (name.clone(), card.clone())));
            }
        }
        // Only a guess, and only at what to read first: the cards people asked for.
        queue.sort_by_key(|(_, card)| card.as_str().contains('~'));
        let mut queue = queue.into_iter();
        let (mut read_some, mut problems) = (false, BTreeMap::new());
        let began = Instant::now();
        let mut reads = JoinSet::new();
        loop {
            while reads.len() < AT_ONCE
                && began.elapsed() < CATCH_UP
                && let Some((name, card)) = queue.next()
            {
                reads.spawn(async move {
                    let seen = match name.parse() {
                        Ok(epoch) => view(&epoch, &card).await,
                        Err(why) => Err(Error::Input(why)),
                    };
                    (name, card, seen)
                });
            }
            match timeout_at(began + PATIENCE, reads.join_next()).await {
                Ok(Some(Ok((name, card, Ok(seen))))) => {
                    if let Some(epoch) = self.0.get_mut(&name) {
                        read_some |= epoch.end(&card, &seen);
                    }
                }
                Ok(Some(Ok((name, card, Err(error))))) => {
                    problems
                        .entry(name)
                        .or_insert_with(|| format!("{card}: {error}"));
                }
                Ok(Some(Err(error))) => eprintln!("cm board: reading a card: {error}"),
                // All read, or those left took too long and are dropped here.
                Ok(None) | Err(_) => return (read_some, problems),
            }
        }
    }
}

type MachineWaits = BTreeMap<String, String>;

async fn read(
    name: &str,
    read_to: Option<(String, u64)>,
) -> Result<(Events, Board, MachineWaits), Error> {
    let epoch: Id = name.parse().map_err(Error::Input)?;
    let client = with(&epoch, "read")?;
    let (lineage, after) = read_to.unzip();
    let events = call!(client, list_events, name, after, lineage.as_deref())?;
    let board = call!(client, get_board, name, None)?;
    // The live board carries no notes. Read just the ship gates on each refresh,
    // including ones between claims, and show the wait on their subjects too.
    let mut waits = MachineWaits::new();
    for line in &board.cards {
        if same(&line.lane, crate::run::SHIP)
            && let Some(subject) = &line.subject
            && matches!(line.state, StateWord::Working | StateWord::Planned)
        {
            let gate = call!(client, get_card, name, &line.card)?;
            if gate.lineage == events.lineage
                && let Some(wait) = crate::run::machine_wait(&gate)
            {
                waits.insert(key(&line.card), wait.clone());
                waits.insert(key(subject), wait);
            }
        }
    }
    Ok((events, board, waits))
}
