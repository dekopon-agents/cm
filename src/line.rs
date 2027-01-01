//! A card line: the versions of one work card, as the API keeps them. Every registration
//! says which card it follows, or that it starts a line. Before `cm card create` or `cm child`
//! registers a successor, cm counts builds that spent their review rounds since the last
//! ship or owner answer. At two, cm refuses the successor and files a question on `disputes`.
//! An operator can file it before drafting a successor with `cm card stop`. For `cm decide
//! replace`, the adjudicator escalates the yield instead of filing.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::Ctx;
use crate::api;
use crate::api::types::{
    self, CardView, EventView, FileBody, FormView, LineAnswer, LineCard, LineView, Logged, Problem,
    ProblemPlainCode, Receipt, RestartWord, RoleView, StateView, StateWord, VerdictWord, WhyWord,
};
use crate::error::Error;
use crate::git::{self, Oid};
use crate::id::{Id, same};
use crate::lanes::DISPUTES;
use crate::plan::{Header, call, view, with};
use crate::reason::one_line;

/// The lanes where a card waits for a person.
const PEOPLE: [&str; 2] = [DISPUTES, "mac"];

/// How many failed builds stop a line after a restart.
const STOPS_AT: usize = 2;

pub(crate) const COUNT_RULE: &str =
    "A build counts when it runs out of review rounds. Preflight returns do not count.";

/// What a registration says of its card's line. A child on a work lane must say which.
#[derive(clap::Args)]
pub struct Said {
    /// Add this if the card is another try at that card's work, so its failed builds count.
    #[arg(long, value_name = "CARD")]
    follows: Option<Id>,
    /// Start a line of its own (the default for card create).
    #[arg(long)]
    new_line: bool,
}

impl Said {
    /// Resolve the file and command together, before counting failed builds or pushing.
    pub fn create(mut self, lane: &Id, header: Option<Header>) -> Result<Option<Id>, Error> {
        if let Some(header) = header {
            self.agree(lane, header)?;
        }
        if self.follows.is_none() && !person(lane.as_str()) {
            self.new_line = true;
        }
        self.follows(lane)
    }

    pub fn child(mut self, lane: &Id, text: &str) -> Result<Option<Id>, Error> {
        match Header::read(text) {
            Ok(header) => self.agree(lane, header)?,
            Err(crate::plan::Unheaded::Missing) => {}
            Err(why) => return Err(Error::Input(why.to_string())),
        }
        self.follows(lane)
    }

    fn agree(&mut self, lane: &Id, header: Header) -> Result<(), Error> {
        let mut conflicts = Vec::new();
        if let Some(given) = header.lane
            && given != *lane
        {
            conflicts.push(format!("lane {lane} differs from header lane {given}"));
        }
        if let Some(given) = header.follows {
            if self.new_line {
                conflicts.push(format!("header follows {given} conflicts with --new-line"));
            }
            if let Some(said) = &self.follows
                && *said != given
            {
                conflicts.push(format!(
                    "--follows {said} differs from header follows {given}"
                ));
            }
            self.follows = Some(given);
        }
        if !conflicts.is_empty() {
            return Err(Error::Input(format!(
                "{}. Make the command and header agree",
                conflicts.join("; ")
            )));
        }
        Ok(())
    }

    /// The card a new card on `lane` follows. `None` where it starts a line, and on a
    /// person's lane, where a card is no version of one.
    fn follows(self, lane: &Id) -> Result<Option<Id>, Error> {
        let refused = match (person(lane.as_str()), self.follows, self.new_line) {
            (false, Some(card), false) => return Ok(Some(card)),
            (false, None, true) | (true, None, false) => return Ok(None),
            (false, None, false) => Refused::Unsaid,
            (false, Some(_), true) => Refused::Both,
            (true, Some(_), _) | (true, None, true) => Refused::Apart { lane: lane.clone() },
        };
        Err(Error::Line(refused))
    }
}

/// What cm refuses of a line before anything is sent.
#[derive(Debug)]
pub enum Refused {
    /// Neither `--follows` nor `--new-line`, on a work lane.
    Unsaid,
    /// Both of them.
    Both,
    /// Either of them on a person's lane.
    Apart { lane: Id },
    /// An answer put on a card on a person's lane.
    Answer { card: String, lane: String },
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const CHOOSE: &str = "Add --follows <card> if this is another try at that card's work, \
             so its failed builds count. Otherwise add --new-line.";
        match self {
            Self::Unsaid => f.write_str(CHOOSE),
            Self::Both => write!(
                f,
                "Give one of --follows and --new-line, not both. {CHOOSE}"
            ),
            Self::Apart { lane } => write!(
                f,
                "A card on {lane} is no version of a line: leave out --follows and --new-line."
            ),
            Self::Answer { card, lane } => write!(
                f,
                "{card} is on {lane}, so it is no version of a line: put the answer on the version that failed, or ship a stop card with: cm answer --card <stop card> ship --commit <commit that holds the answer> --summary \"<the answer>\""
            ),
        }
    }
}

/// A line as read, and what its count restarts from.
struct Counted {
    epoch: Id,
    line: LineView,
    restart: Restart,
    /// Failed builds since the restart.
    failed_builds: usize,
    /// The cards on `disputes` named like its stop card, filed since the restart and live, newest
    /// first.
    live: Vec<Created>,
    /// Every card the epoch's events created.
    created: Vec<Created>,
}

/// What a line's count restarts from.
enum Restart {
    /// Nothing yet: it counts every failed build.
    Began,
    /// A version that shipped.
    Shipped(String),
    /// The owner's answer, noted on a version.
    Answered(LineAnswer),
    /// The filing of a stop card the owner has answered since, and that answer.
    Stopped { card: String, answer: String },
}

impl fmt::Display for Restart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Began => f.write_str("the line began"),
            Self::Shipped(card) => write!(f, "{card} shipped"),
            Self::Answered(answer) => write!(f, "the owner's answer on {}", answer.card),
            Self::Stopped { card, .. } => write!(f, "{card} was filed"),
        }
    }
}

#[derive(Clone, Copy)]
enum Rows {
    /// Every version with its current state, as printed by `cm card show --line`.
    Live,
    /// Keep the queued file identical when a bug closes or a version moves or changes state.
    Question,
}

impl Counted {
    fn text(&self, show: Rows) -> String {
        format!(
            "{}\n{COUNT_RULE}\nfailed builds since {}: {}",
            rows(&self.line, show),
            self.restart,
            self.failed_builds
        )
    }
}

/// Versions oldest first, with each answer of the owner's where it falls.
fn rows(line: &LineView, show: Rows) -> String {
    let mut rows: Vec<(u64, String)> = line
        .cards
        .iter()
        .filter(|c| matches!(show, Rows::Live) || !c.refusals.is_empty())
        .map(|c| (c.seq, row(c, show)))
        .collect();
    rows.extend(line.answers.iter().map(|a| {
        let words = one_line(&a.words);
        (a.seq, format!("owner ({}): {words}", short(&a.commit)))
    }));
    rows.sort_by_key(|(seq, _)| *seq);
    let rows: Vec<String> = rows.into_iter().map(|(_, row)| row).collect();
    rows.join("\n")
}

/// The version and its refusals, with the current lane and state only in command output.
fn row(card: &LineCard, show: Rows) -> String {
    let mut text = format!("v{} {}", card.version, card.card);
    if matches!(show, Rows::Live) {
        text.push_str(&format!(" {} {}", card.lane, card.state));
    }
    for refusal in &card.refusals {
        let by = match refusal.why {
            WhyWord::Refusal => "preflight".to_owned(),
            WhyWord::CapRounds => "round cap".to_owned(),
            other => other.to_string(),
        };
        text.push_str(&format!("; {by}, {}", refusal.bug));
        if let Some(reason) = &refusal.reason {
            text.push_str(&format!(": {}", one_line(reason)));
        }
    }
    text
}

/// A commit's first seven characters.
fn short(commit: &str) -> &str {
    commit.get(..7).unwrap_or(commit)
}

/// The count of `line`: its failed builds after the newest of its last ship, the owner's last
/// answer on a version, and the filing of the last stop card filed that has shipped. So
/// shipping a stop card covers the failed builds it was filed for and no later ones. A stop card
/// filed before the ship or the answer changes nothing, and is not read.
async fn count(
    read: &api::Client,
    epoch: &Id,
    line: LineView,
    checkout: &mut Checkout,
    events: Option<&[Logged]>,
) -> Result<Counted, Error> {
    let (mut restart, mut since) = match &line.restart {
        None => (Restart::Began, 0),
        Some(at) => match at.kind {
            RestartWord::Shipped => (Restart::Shipped(at.card.clone()), at.seq),
            RestartWord::Answer => {
                let answer = line.answers.iter().find(|a| a.seq == at.seq);
                let answer = answer.ok_or_else(|| Error::BadReply {
                    operation: "get_card_line",
                    why: format!("the line restarts at answer {}, which it lacks", at.seq),
                })?;
                (Restart::Answered(answer.clone()), at.seq)
            }
        },
    };
    let created = match events {
        Some(entries) => created(entries),
        None => created(&call!(read, list_events, epoch.as_str(), None, None, None)?.entries),
    };
    let mut named: Vec<&Created> = created
        .iter()
        .filter(|c| c.seq > since && is_stop(&c.card, &line.line))
        .collect();
    named.sort_by_key(|c| std::cmp::Reverse(c.seq));
    let mut live = Vec::new();
    for made in named {
        let seen = call!(read, get_card, epoch.as_str(), &made.card)
            .map_err(|why| untold(epoch, &made.card, &why))?;
        if !same(&seen.line.lane, DISPUTES) {
            continue;
        }
        match seen.line.state {
            StateWord::Planned | StateWord::Working | StateWord::Submitted => {
                live.push(made.clone());
            }
            StateWord::Shipped if checkout.asks_the_owner(epoch, made)? => {
                let (card, answer) = (made.card.clone(), answer(&seen));
                (restart, since) = (Restart::Stopped { card, answer }, made.seq);
                break;
            }
            StateWord::Shipped | StateWord::Cancelled => {}
        }
    }
    let failed_builds = line.refusals_since.iter().filter(|r| r.seq > since).count();
    Ok(Counted {
        epoch: epoch.clone(),
        line,
        restart,
        failed_builds,
        live,
        created,
    })
}

/// Read a version's line and keep the checkout used to count it for any filing.
async fn read_line(epoch: &Id, card: &str, mut checkout: Checkout) -> Result<Filing, Error> {
    let read = with(epoch, "read")?;
    let line = call!(read, get_card_line, epoch.as_str(), card).map_err(|why| {
        Error::Input(format!(
            "the line of {card} in epoch {epoch} can't be read, so its failed builds can't be counted: {why}"
        ))
    })?;
    let counted = count(&read, epoch, line, &mut checkout, None).await?;
    Ok(Filing { counted, checkout })
}

/// The line of `follows`, which a card registered from `file` would join, after two failed
/// builds. Below that, print the answer that restarted the count, if any.
async fn stopped(epoch: &Id, follows: &str, file: &Path) -> Result<Option<Filing>, Error> {
    let filing = read_line(epoch, follows, Checkout::of(file)).await?;
    if filing.counted.failed_builds >= STOPS_AT {
        return Ok(Some(filing));
    }
    match &filing.counted.restart {
        Restart::Stopped { card, answer } => {
            eprintln!("The owner answered {card}, the stop card of this line: {answer}");
        }
        Restart::Answered(answer) => eprintln!(
            "The owner answered on {} ({}): {}",
            answer.card,
            short(&answer.commit),
            answer.words
        ),
        Restart::Began | Restart::Shipped(_) => {}
    }
    Ok(None)
}

/// What a stopped line needs to file its stop card.
struct Filing {
    counted: Counted,
    checkout: Checkout,
}

struct Question {
    card: String,
    path: String,
    text: String,
}

enum Template {
    Current,
    /// Only for matching an unregistered question already on main.
    Previous,
}

pub enum Source<'a> {
    Loop(&'a api::Client, &'a api::Client),
    Hand,
    Child,
}

/// Before a card that follows `follows` is registered from `file`: at two failed builds,
/// refuse the successor and file the line's stop card unless one is waiting.
pub async fn check(epoch: &Id, follows: &Id, file: &Path, source: Source<'_>) -> Result<(), Error> {
    let Some(mut filing) = stopped(epoch, follows.as_str(), file).await? else {
        return Ok(());
    };
    let line = filing.counted.text(Rows::Live);
    Err(Error::LineStopped(Box::new(Stopped {
        line,
        stop: Some(filing.question(source).await?),
    })))
}

/// An operator can ask before there is a draft. Report the count even if filing fails.
pub async fn stop(ctx: &Ctx, card: &Id) -> Result<(), Error> {
    let mut filing = read_line(ctx.epoch()?, card.as_str(), Checkout::here()).await?;
    let result = if filing.counted.failed_builds >= STOPS_AT {
        filing
            .question(Source::Hand)
            .await
            .and_then(Stop::report)
            .map(Some)
    } else {
        Ok(None)
    };
    let counted = &filing.counted;
    let question = match &result {
        Ok(question) => question.as_deref(),
        Err(_) => None,
    };
    #[derive(serde::Serialize)]
    struct Report<'a> {
        line: &'a LineView,
        since: String,
        count: usize,
        question: Option<&'a str>,
    }
    let report = Report {
        line: &counted.line,
        since: counted.restart.to_string(),
        count: counted.failed_builds,
        question,
    };
    ctx.show(&report, || {
        let line = counted.text(Rows::Live);
        match question {
            Some(status) => format!("{line}\n{status}"),
            None => line,
        }
    })?;
    result.map(|_| ())
}

/// Keep the refusal on the board even if the question cannot be filed.
pub(crate) async fn check_registration(
    run: &api::Client,
    read: &api::Client,
    epoch: &Id,
    follows: &Id,
    (root, tip): (&Path, &Oid),
    events: &[Logged],
    pending: &[&Id],
) -> Result<(), Error> {
    let line = call!(read, get_card_line, epoch.as_str(), follows.as_str())?;
    // Only a shipped stop card can reduce the API's count further.
    if line.refusals_since.len() < STOPS_AT {
        return Ok(());
    }
    let mut checkout = Checkout::at(root);
    checkout.main = Some(Main {
        root: root.to_owned(),
        tip: tip.clone(),
    });
    let counted = count(read, epoch, line, &mut checkout, Some(events)).await?;
    if counted.failed_builds >= STOPS_AT {
        let mut filing = Filing { counted, checkout };
        // The batch already owns these questions. Register them once.
        let queued = pending
            .iter()
            .find(|id| is_stop(id.as_str(), &filing.counted.line.line));
        let result = match filing.waiting() {
            Ok(Some(card)) => format!("{card} is already waiting"),
            Err(why) => why.to_string(),
            Ok(None) if let Some(card) = queued => format!("{card} queued for registration"),
            Ok(None) => match filing.file(Source::Loop(run, read)).await {
                (card, End::Filed) => format!("filed {card} on {DISPUTES}"),
                (_, End::Pending(why)) => why.to_string(),
                (card, End::Unfiled { why, .. }) => format!("could not file {card}: {why}"),
                (card, _) => format!("{card} queued for registration"),
            },
        };
        return Err(Error::Input(format!(
            "the line of {follows} stops at {STOPS_AT} failed builds ({result}). {COUNT_RULE}"
        )));
    }
    Ok(())
}

/// As [`check`] for a yield's replacement, which follows the yield's subject. An adjudicator
/// has only the read and adjudicate tokens: nothing is filed, and the yield goes to the owner.
pub async fn check_replace(epoch: &Id, follows: &str, file: &Path) -> Result<(), Error> {
    match stopped(epoch, follows, file).await? {
        None => Ok(()),
        Some(filing) => Err(Error::LineStopped(Box::new(Stopped {
            line: filing.counted.text(Rows::Live),
            stop: None,
        }))),
    }
}

/// `cm card show --line`: the line of `card`, or that a pruned epoch has none to show. With
/// `--json`, the API's own read, and its refusal where there is none. When failed builds can't
/// be counted, the versions are printed and the command fails.
pub async fn show(ctx: &Ctx, card: &Id) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let read = with(epoch, "read")?;
    let line = match call!(read, get_card_line, epoch.as_str(), card.as_str()) {
        Err(Error::Refused(Problem::Plain(why)))
            if why.code == ProblemPlainCode::HistoryUnavailable && !ctx.json =>
        {
            println!("the line of {card} is unavailable: {}", why.sentence);
            return Ok(());
        }
        line => line?,
    };
    if ctx.json {
        return ctx.show(&line, String::new);
    }
    let versions = rows(&line, Rows::Live);
    match count(&read, epoch, line, &mut Checkout::here(), None).await {
        Ok(counted) => {
            println!("{}", counted.text(Rows::Live));
            Ok(())
        }
        // The versions were read all the same, and a caller can tell the count is missing.
        Err(why) => {
            println!("{versions}");
            Err(Error::LineUncounted(Box::new(why)))
        }
    }
}

/// Refuses the owner's answer on a card on a person's lane, which is no version of a line.
pub async fn takes_answer(epoch: &Id, card: &Id) -> Result<(), Error> {
    let line = view(epoch, card).await?.line;
    match person(&line.lane) {
        false => Ok(()),
        true => Err(Error::Line(Refused::Answer {
            card: line.card,
            lane: line.lane,
        })),
    }
}

/// The line stopped after two failed builds.
#[derive(Debug)]
pub struct Stopped {
    /// The line, as `cm card show --line` prints it.
    line: String,
    /// Its stop card. `None` for an adjudicator, who escalates instead.
    stop: Option<Stop>,
}

/// The line's stop card, in the line's epoch.
#[derive(Debug)]
struct Stop {
    card: String,
    epoch: Id,
    end: End,
}

#[derive(Debug)]
enum End {
    /// Filed now, on `disputes`.
    Filed,
    Queued,
    Pending(Box<Error>),
    /// Already waiting for the owner: nothing filed.
    Waiting,
    /// Written but not filed: its text, and why.
    Unfiled {
        text: String,
        why: Box<Error>,
    },
}

impl fmt::Display for Stopped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "the card line's versions:\n{}", self.line)?;
        write!(f, "This line stops at {STOPS_AT} failed builds. ")?;
        let Some(stop) = &self.stop else {
            return f.write_str(
                "It is the owner's. Escalate the yield with `cm escalate`. No stop card was filed.",
            );
        };
        let Stop { card, epoch, end } = stop;
        write!(
            f,
            "Do not write another version until the owner answers {card}.\n{stop}"
        )?;
        if !matches!(end, End::Filed | End::Waiting) {
            return Ok(());
        }
        // How the operator records an answer the owner has already given to the stop card.
        write!(
            f,
            "\nIf the owner has already answered, the operator records it with: cm --epoch {epoch} answer --card {card} ship --commit <commit that holds the answer> --summary \"<the answer>\". Then register this version again."
        )
    }
}

impl Stop {
    fn report(self) -> Result<String, Error> {
        match self.end {
            End::Pending(why) => Err(*why),
            End::Unfiled { .. } => Err(Error::Input(self.to_string())),
            End::Filed | End::Waiting | End::Queued => Ok(self.to_string()),
        }
    }
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { card, epoch, end } = self;
        match end {
            End::Pending(why) => why.fmt(f),
            End::Queued => write!(
                f,
                "queued {card} on main for the loop to register on {DISPUTES} in epoch {epoch}"
            ),
            End::Filed => write!(f, "filed {card} on {DISPUTES} in epoch {epoch}"),
            End::Waiting => write!(f, "{card} is already waiting: nothing filed"),
            End::Unfiled { text, why } => write!(
                f,
                "could not file {card}: {why}\nits text, to file by hand:\n{text}"
            ),
        }
    }
}

/// Whether the API answered that it knows no such epoch.
pub(crate) fn no_such_epoch(error: &Error) -> bool {
    matches!(error, Error::Refused(Problem::Plain(p)) if p.code == ProblemPlainCode::NoSuchEpoch)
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

/// Whether `card` is named as a stop card of `line`: `<line>-stopped` or `<line>-stopped-<n>`.
fn is_stop(card: &str, line: &str) -> bool {
    after(card, &format!("{line}-stopped"))
        .is_some_and(|rest| rest.is_empty() || rest.strip_prefix('-').is_some_and(digits))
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

/// A card's create event.
#[derive(Clone)]
struct Created {
    card: String,
    seq: u64,
    /// The revision its file was registered at: its reference and hash.
    file: types::Pin,
}

/// The cards an epoch's events created.
fn created(events: &[Logged]) -> Vec<Created> {
    events
        .iter()
        .filter_map(|row| match (&row.event, &row.receipt) {
            (Some(EventView::CreateView(event)), Some(Receipt::Created(receipt))) => {
                Some(Created {
                    card: receipt.card.clone(),
                    seq: row.seq,
                    file: event.file.clone(),
                })
            }
            _ => None,
        })
        .collect()
}

/// Why a card named like a stop card of a line can't be told for one.
fn untold(epoch: &Id, card: &str, why: &Error) -> Error {
    Error::Input(format!(
        "can't tell whether {card} in epoch {epoch} is this line's stop card: {why}"
    ))
}

/// A gate's judgement in a row: the gate and its verdict. A verdict, or a forced ship of the
/// gate, which carries a verdict of its own.
pub(crate) fn judged(row: &Logged) -> Option<(&str, Option<VerdictWord>)> {
    match &row.event {
        Some(EventView::VerdictView(verdict)) => {
            Some((verdict.card.as_str(), Some(verdict.verdict)))
        }
        Some(EventView::ForceView(force)) => match &force.form {
            FormView::ShipForm(ship) => Some((force.card.as_str(), ship.verdict)),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a person works the lane.
pub(crate) fn person(lane: &str) -> bool {
    PEOPLE.iter().any(|p| same(p, lane))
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

/// The time `at` as `YYYY-MM-DD HH:MM UTC`.
pub fn utc(at: u64) -> String {
    match i64::try_from(at).map(time::OffsetDateTime::from_unix_timestamp) {
        Ok(Ok(at)) => format!("{} {:02}:{:02} UTC", at.date(), at.hour(), at.minute()),
        Ok(Err(_)) | Err(_) => format!("{at} (seconds since 1970)"),
    }
}

/// The time of day `at` as `HH:MMZ`.
pub fn clock(at: u64) -> String {
    match i64::try_from(at).map(time::OffsetDateTime::from_unix_timestamp) {
        Ok(Ok(at)) => format!("{:02}:{:02}Z", at.hour(), at.minute()),
        Ok(Err(_)) | Err(_) => utc(at),
    }
}

/// The `name` the API requires in the header of the file of `card` in `epoch`.
pub(crate) fn card_name(epoch: &Id, card: &str) -> String {
    format!("cmrn:{epoch}:card/{card}")
}

/// `text` as a TOML basic string.
fn toml_string(text: &str) -> String {
    toml::Value::String(text.to_owned()).to_string()
}

/// The checkout the card files are read from, and origin's main there, fetched once when a
/// file is first read.
struct Checkout {
    /// A folder in it.
    dir: PathBuf,
    main: Option<Main>,
}

#[derive(Clone)]
struct Main {
    root: PathBuf,
    tip: Oid,
}

impl Checkout {
    /// The checkout `file` is in.
    fn of(file: &Path) -> Self {
        Self::at(file.parent().unwrap_or(Path::new("")))
    }

    /// The checkout cm was started in.
    fn here() -> Self {
        Self::at(Path::new(""))
    }

    fn at(dir: &Path) -> Self {
        let dir = match dir.as_os_str().is_empty() {
            true => Path::new("."),
            false => dir,
        };
        Self {
            dir: dir.to_path_buf(),
            main: None,
        }
    }

    /// Its top folder and origin's main, fetched on the first call.
    fn main(&mut self) -> Result<Main, Error> {
        if let Some(main) = &self.main {
            return Ok(main.clone());
        }
        let (root, _) = git::folder(&self.dir)?;
        let tip = git::main_tip(&root)?;
        Ok(self.main.insert(Main { root, tip }).clone())
    }

    /// A card's file at its pin, main fetched first so a commit another checkout pushed is
    /// here.
    fn pinned(&mut self, epoch: &Id, card: &str, pin: &types::Pin) -> Result<FileBody, Error> {
        let (file, name) = (format!("{card}.md"), card_name(epoch, card));
        git::pinned_card(&self.main()?.root, pin, &file, &name)
    }

    /// Whether a card on `disputes` named like a line's stop card is one: the file it was
    /// registered from has the class `owner-question`. Its title is its writer's own.
    fn asks_the_owner(&mut self, epoch: &Id, made: &Created) -> Result<bool, Error> {
        let header = self
            .pinned(epoch, &made.card, &made.file)
            .and_then(|body| Header::read(&body.text).map_err(|why| Error::Input(why.to_string())))
            .map_err(|why| untold(epoch, &made.card, &why))?;
        let asks = |class: &String| class.eq_ignore_ascii_case("owner-question");
        Ok(header.classes.iter().any(asks))
    }

    /// What origin's main holds at `path`, if anything.
    fn on_main(&mut self, path: &str) -> Result<Option<String>, Error> {
        let Main { root, tip } = self.main()?;
        let listed = git::literal(&root, &["ls-tree", "--full-tree", tip.as_str(), "--", path])?;
        match listed.is_empty() {
            true => Ok(None),
            false => Ok(Some(git::revision(&root, path, &tip)?.text)),
        }
    }
}

impl Filing {
    async fn question(&mut self, source: Source<'_>) -> Result<Stop, Error> {
        let (card, end) = match self.waiting()? {
            Some(card) => (card, End::Waiting),
            None => self.file(source).await,
        };
        Ok(Stop {
            card,
            epoch: self.counted.epoch.clone(),
            end,
        })
    }

    /// The line's stop card filed since the restart that waits for the owner, if any.
    fn waiting(&mut self) -> Result<Option<String>, Error> {
        for made in &self.counted.live {
            if self.checkout.asks_the_owner(&self.counted.epoch, made)? {
                return Ok(Some(made.card.clone()));
            }
        }
        Ok(None)
    }

    /// Writes the line's stop card in the scanner's folder and queues it for `disputes`.
    /// On failure, return the reason and the question to file by hand.
    async fn file(&mut self, source: Source<'_>) -> (String, End) {
        let repo = match self.newest_repo().await {
            Ok(repo) => repo,
            Err(why) => {
                let line = &self.counted.line.line;
                let id = self.ids().next().unwrap_or(format!("{line}-stopped"));
                return self.unfiled(id, "(unknown)", why);
            }
        };
        let question = match self.free_id(&repo) {
            Ok(free) => free,
            Err(why) => {
                let id = format!("{}-stopped", self.counted.line.line);
                return self.unfiled(id, &repo, why);
            }
        };
        let end = match self.register(&question, source).await {
            Ok(end) => end,
            Err(why) => End::Unfiled {
                text: question.text,
                why: Box::new(why),
            },
        };
        (question.card, end)
    }

    fn unfiled(&self, card: String, repo: &str, why: Error) -> (String, End) {
        let text = self.text(&card, repo, Template::Current);
        let why = Box::new(why);
        (card, End::Unfiled { text, why })
    }

    async fn newest_repo(&mut self) -> Result<String, Error> {
        let (epoch, line) = (&self.counted.epoch, &self.counted.line);
        let version = line.cards.last().ok_or_else(|| Error::BadReply {
            operation: "get_card_line",
            why: format!("the line {} has no version", line.line),
        })?;
        let read = with(epoch, "read")?;
        let seen = call!(read, get_card, epoch.as_str(), &version.card)?;
        let RoleView::WorkView(role) = &seen.detail.role else {
            return Err(Error::Input(format!("{} is no work card", version.card)));
        };
        let body = self.checkout.pinned(epoch, &version.card, &role.file)?;
        Header::read(&body.text)
            .map_err(|why| Error::Input(why.to_string()))
            .and_then(|header| {
                header
                    .repo
                    .ok_or_else(|| Error::Input("its header names no repo".to_owned()))
            })
            .map_err(|why| {
                Error::Input(format!(
                    "the newest version {}'s file, at its current pin, gives no repo: {why}",
                    version.card
                ))
            })
    }

    /// `<line>-stopped`, `<line>-stopped-2`, … without those the epoch created.
    fn ids(&self) -> impl Iterator<Item = String> {
        let Counted { line, created, .. } = &self.counted;
        let line = &line.line;
        std::iter::once(format!("{line}-stopped"))
            .chain((2u32..1000).map(move |n| format!("{line}-stopped-{n}")))
            .filter(|id| !created.iter().any(|c| same(&c.card, id)))
    }

    /// Reuse an exact match in the scanner's folder with the bytes the scan will register.
    fn free_id(&mut self, repo: &str) -> Result<Question, Error> {
        let ids: Vec<String> = self.ids().collect();
        for card in ids {
            let path = crate::card_files::card_path(&self.counted.epoch, &card);
            let current = self.text(&card, repo, Template::Current);
            let text = match self.checkout.on_main(&path)? {
                None => current,
                Some(held)
                    if held == current || held == self.text(&card, repo, Template::Previous) =>
                {
                    held
                }
                Some(_) => continue,
            };
            return Ok(Question { card, path, text });
        }
        let line = &self.counted.line.line;
        Err(Error::Input(format!(
            "every id from {line}-stopped to {line}-stopped-999 is taken"
        )))
    }

    /// The stop card's text, as the card `id`.
    fn text(&self, id: &str, repo: &str, template: Template) -> String {
        let Counted {
            epoch,
            line,
            failed_builds,
            restart,
            ..
        } = &self.counted;
        let subject = format!("The card line {}", line.line);
        let (title, opening, history) = match template {
            Template::Current => {
                let stopped = format!("{subject} stopped after {failed_builds} failed builds");
                (
                    format!("{stopped}. What next?"),
                    format!("{stopped} and awaits the owner's answer."),
                    self.counted.text(Rows::Question),
                )
            }
            Template::Previous => (
                format!("{subject} stopped after {failed_builds} refusals: what next?"),
                format!(
                    "{subject} was refused {failed_builds} times and stops until the owner answers this card."
                ),
                format!(
                    "{}\nrefusals since {restart}: {failed_builds}",
                    rows(line, Rows::Question)
                ),
            ),
        };
        format!(
            "+++\nname = {name}\ntitle = {title}\nclasses = [\"owner-question\"]\nlane = \"{DISPUTES}\"\nrepo = {repo}\nrelies_on = []\n+++\n\n\
             {opening}\n\n\
             ```text\n{history}\n```\n\n\
             ## Outcome\n\nThe owner says what happens to the line: drop it, or what the next version must change.\n\n\
             ## Acceptance\n\nAn answer from the owner.\n",
            name = toml_string(&card_name(epoch, id)),
            title = toml_string(&title),
            repo = toml_string(repo),
        )
    }

    /// Puts the stop card's file alone on origin's main at `path`, without moving the
    /// checkout, and creates the card on `disputes`.
    async fn register(&mut self, question: &Question, source: Source<'_>) -> Result<End, Error> {
        let Question { card, path, text } = question;
        let epoch = &self.counted.epoch;
        let id: Id = card.parse().map_err(Error::Input)?;
        let file = git::queue_question(&self.checkout.main()?.root, path, text)?;
        let clients = match source {
            Source::Child => return Ok(End::Queued),
            Source::Loop(run, read) => Some((run, read)),
            Source::Hand => None,
        };
        Ok(
            match register_question(clients, epoch, &id, &file.hash).await {
                Ok(()) => End::Filed,
                Err(why) => End::Pending(Box::new(why)),
            },
        )
    }
}

/// Registration reads main independently. Even a successful reply only identifies
/// the name. Check what actually won the race before reporting the question filed.
pub(crate) async fn register_question(
    clients: Option<(&api::Client, &api::Client)>,
    epoch: &Id,
    card: &Id,
    hash: &str,
) -> Result<(), Error> {
    let result = async {
        let owned;
        let (run, read) = match clients {
            Some(pair) => pair,
            None => {
                owned = (with(epoch, "run")?, with(epoch, "read")?);
                (&owned.0, &owned.1)
            }
        };
        let body = types::RegisterCard {
            lane: DISPUTES.into(),
        };
        match call!(run, register_card, epoch.as_str(), card.as_str(), &body) {
            Ok(_) => (),
            Err(Error::Refused(Problem::Plain(why)))
                if why.code == ProblemPlainCode::CardExists => {}
            Err(why) => return Err(why),
        }
        let history = match call!(read, get_card, epoch.as_str(), card.as_str()) {
            Ok(view) => view.history,
            Err(Error::Refused(Problem::Plain(why)))
                if why.code == ProblemPlainCode::WrongScope =>
            {
                call!(read, list_events, epoch.as_str(), None, None, None)?.entries
            }
            Err(why) => return Err(why),
        };
        confirm(&history, card, hash, None)
    }
    .await;
    result.map_err(|why| {
        Error::Input(format!(
            "queued {card} on main, registration unconfirmed: {why}"
        ))
    })
}

pub(crate) fn confirm(
    events: &[Logged],
    card: &Id,
    hash: &str,
    registered_path: Option<(&Path, &str)>,
) -> Result<(), Error> {
    for row in events {
        if let (Some(EventView::CreateView(event)), Some(Receipt::Created(receipt))) =
            (&row.event, &row.receipt)
            && same(&receipt.card, card.as_str())
        {
            if same(&event.lane, DISPUTES) {
                if same(&event.file.hash, hash) {
                    return Ok(());
                }
                // During a later scan an ordinary edit is fine if this very
                // path held the registered file at creation. A fresh registration
                // always has to match the bytes just queued.
                if let Some((root, path)) = registered_path {
                    match git::pinned(root, &event.file, vec![path.to_owned()]) {
                        Ok(_) => return Ok(()),
                        Err(why) => tracing::debug!("checking the original question {card}: {why}"),
                    }
                }
            }
            return Err(Error::Input(format!(
                "{card} was registered with a different file or destination. Check the create event before retrying"
            )));
        }
    }
    Err(Error::Input(format!(
        "no create event for {card} yet. Check again next pass"
    )))
}

/// The last child put in front under this bug, across all its claims. Read the create
/// event so a later re-pin or a change in the child's standing cannot change the answer.
pub(crate) async fn front_commit(epoch: &Id, bug: &str) -> Result<Oid, Error> {
    let events = call!(
        with(epoch, "read")?,
        list_events,
        epoch.as_str(),
        None,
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
    use super::{bug_subject, is_stop};

    #[test]
    fn a_stop_card_and_a_bug_are_known_by_their_suffix() {
        for stop in ["x-3-stopped", "X-3-Stopped", "x-3-stopped-2"] {
            assert!(is_stop(stop, "x-3"), "{stop}");
        }
        for other in ["x-stopped", "x-3-stopped-", "x-3-stopped-b", "x-3-stopped2"] {
            assert!(!is_stop(other, "x-3"), "{other}");
        }
        assert_eq!(bug_subject("x-2~bug~1").as_deref(), Some("x-2"));
        assert_eq!(bug_subject("x~pre~1"), None);
    }
}
