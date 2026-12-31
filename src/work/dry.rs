//! `cm work --until-dry`: one card after another, each with its own launch, until the lane has
//! none to give. It is for a worker that wakes by the clock, which may find nothing.

use std::fmt;
use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use serde_json::json;

use super::{Halt, Launch, Said, Turn, Worker, one};
use crate::api::{self, types};
use crate::error::Error;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::reason::one_line;
use crate::{Ctx, Out, telemetry};

#[derive(clap::Args)]
pub struct DryArgs {
    /// Take one card after another until the lane has none, is full or is paused, then exit 0.
    /// Each card gets its own launch, clone and agent, and costs what one cm work does.
    /// Standard output gets one line a card and a last line saying why it ended (with --json,
    /// one object each). The rest goes to standard error. Two claims in a row that are given
    /// back end it with an error, and so does what ends a plain cm work before its claim.
    /// Example: cm work --lane build --until-dry --cards 3 --for 2h
    #[arg(long, conflicts_with_all = ["worktree", "resend", "launch", "card", "command"])]
    until_dry: bool,
    /// Start no more than N cards.
    #[arg(long, value_name = "N", requires = "until_dry")]
    cards: Option<NonZeroU32>,
    /// Start no card once this long has passed, such as 30m or 2h. A card under way is finished.
    #[arg(long = "for", value_name = "DURATION", requires = "until_dry", value_parser = length)]
    time: Option<Duration>,
}

pub(super) struct Limits {
    cards: Option<NonZeroU32>,
    time: Option<Duration>,
}

impl DryArgs {
    /// None without `--until-dry`.
    pub(super) fn limits(&self) -> Option<Limits> {
        self.until_dry.then_some(Limits {
            cards: self.cards,
            time: self.time,
        })
    }
}

fn length(text: &str) -> Result<Duration, String> {
    match u64::try_from(crate::tokens::seconds(text)?) {
        Ok(seconds) if seconds > 0 => Ok(Duration::from_secs(seconds)),
        Ok(_) | Err(_) => Err("give a length of time above zero, such as 30m or 2h".to_owned()),
    }
}

/// A claim that ended without a report of its card's work.
#[derive(Debug)]
pub struct GivenBack {
    card: String,
    /// Names the clone the work was in.
    launch: Id,
    why: String,
}

impl fmt::Display for GivenBack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (launch {}): {}", self.card, self.launch, self.why)
    }
}

/// Why no further card is started.
enum End {
    Empty,
    Paused,
    /// Nothing is claimable, and the board that tells a pause could not be read.
    Unclaimable,
    /// Only cards at their attempt cap were left, for which these bug cards were filed.
    Capped(Vec<String>),
    /// In the API's words.
    Full(String),
    Cards(NonZeroU32),
    Time,
}

impl End {
    fn word(&self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Paused => "paused",
            Self::Unclaimable => "unclaimable",
            Self::Capped(_) => "capped",
            Self::Full(_) => "full",
            Self::Cards(_) => "cards",
            Self::Time => "for",
        }
    }

    fn line(&self, lane: &Id) -> String {
        match self {
            Self::Empty => format!("{lane} is empty: no card on it can be claimed now"),
            Self::Paused => format!("{lane} is paused: no card on it can be claimed"),
            Self::Unclaimable => {
                format!("nothing claimable on {lane}: the lane may be empty, waiting or paused")
            }
            Self::Capped(bugs) => format!(
                "nothing claimable on {lane}: only cards at their attempt cap, filed {}",
                bugs.join(" ")
            ),
            Self::Full(sentence) => format!("{lane} is full: {}", one_line(sentence)),
            Self::Cards(most) => format!("stopped on {lane}: --cards {most} is reached"),
            Self::Time => format!("stopped on {lane}: the time --for gives has passed"),
        }
    }
}

pub(super) async fn run(ctx: &Ctx, worker: &Worker, limits: Limits) -> Result<(), Error> {
    let lane = &worker.lane;
    let began = Instant::now();
    let mut cards = 0;
    let mut before = None;
    let mut history = std::cell::RefCell::default();
    let end = loop {
        if let Some(most) = limits.cards.filter(|most| cards >= most.get()) {
            break End::Cards(most);
        }
        if limits.time.is_some_and(|most| began.elapsed() >= most) {
            break End::Time;
        }
        let launch = Launch::resolve(None)?;
        let started = Instant::now();
        let turn = one(ctx, Out::Stderr, worker, &launch, None, &mut history);
        let (card, said) = match Box::pin(telemetry::next_launch(turn)).await {
            Ok(Turn::Worked { card, said }) => (card, said),
            Ok(Turn::Unclaimed(taken)) => match taken.reply {
                Some(types::ClaimReply::Capped(capped)) => break End::Capped(capped.bugs),
                _ => break unclaimable(ctx.epoch()?, lane).await,
            },
            Err(Halt::GivenBack { card, why }) => {
                eprintln!("cm: card {card}: {why}");
                (card, Said::GivenBack(why.to_string()))
            }
            Err(Halt::Error(Error::Refused(types::Problem::Plain(problem))))
                if problem.code == types::ProblemPlainCode::LaneFull =>
            {
                break End::Full(problem.sentence);
            }
            Err(Halt::Error(error)) => return Err(error),
        };
        cards += 1;
        show(ctx, &card, launch.id(), &said, started.elapsed())?;
        before = match (said, before) {
            (Said::GivenBack(why), before) => {
                let now = GivenBack {
                    card,
                    launch: launch.id().clone(),
                    why: one_line(&why),
                };
                if let Some(before) = before {
                    return Err(Error::GivenBackTwice {
                        lane: lane.clone(),
                        claims: Box::new([before, now]),
                    });
                }
                Some(now)
            }
            _ => None,
        };
    };
    let line = end.line(lane);
    ctx.show(
        &json!({"ended": end.word(), "lane": lane, "cards": cards, "why": line}),
        || line.clone(),
    )
}

/// The one line a card gets, as it ends.
fn show(ctx: &Ctx, card: &str, launch: &Id, said: &Said, took: Duration) -> Result<(), Error> {
    let minutes = took.as_secs() / 60;
    let (reported, word, why) = match said {
        Said::Submission => ("submission", None, None),
        Said::Verdict(verdict) => ("verdict", Some(verdict.to_string()), None),
        Said::BugResult(result) => ("bug result", result.map(|word| word.to_string()), None),
        Said::Ask => ("ask", None, None),
        Said::Wait => ("waiting", None, None),
        Said::GivenBack(why) => ("given back", None, Some(one_line(why))),
        Said::Cancelled => ("cancelled", None, None),
    };
    let mut value = json!({"card": card, "launch": launch, "reported": reported,
        "minutes": minutes});
    for (key, text) in [("word", &word), ("reason", &why)] {
        if let Some(text) = text {
            value[key] = json!(text);
        }
    }
    ctx.show(&value, || {
        let word = word.map_or(String::new(), |word| format!(" {word}"));
        let why = why.map_or(String::new(), |why| format!(": {why}"));
        format!("{card}: {reported}{word}, {minutes} min{why}")
    })
}

/// What a refusal with `nothing_claimable` means. The API gives a paused lane the same one as
/// an empty lane, and only its board, which takes the read token, tells them apart.
async fn unclaimable(epoch: &Id, lane: &Id) -> End {
    match paused(epoch, lane).await {
        Ok(true) => End::Paused,
        Ok(false) => End::Empty,
        Err(error) => {
            eprintln!("cm: could not read whether {lane} is paused: {error}");
            End::Unclaimable
        }
    }
}

async fn paused(epoch: &Id, lane: &Id) -> Result<bool, Error> {
    let board = call!(with(epoch, "read")?, get_board, epoch.as_str(), None)?;
    board
        .lanes
        .iter()
        .find(|row| same(&row.lane, lane.as_str()))
        .map(|row| row.paused)
        .ok_or_else(|| Error::BadReply {
            operation: "get_board",
            why: format!("it has no lane {lane}"),
        })
}
