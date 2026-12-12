//! One pass of starts, faults, stalls and the daily copy. The loop launches the workers
//! the pass counts. A one-off pass prints the counts and optionally works the ship lane.

mod forge;
mod gauge;
mod history;
mod repeat;
mod ship;
mod wait;

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};

use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::work::{self, Held, Report, Signer};
use history::History;
use ship::End;

/// The one script lane 0.1.0 has.
const SHIP: &str = "ship";

/// A run of starts that made no claim and pauses a lane: three in a row.
const DEAD: usize = 3;

/// How long a start has to claim before it counts as one that made none: ten minutes, as the
/// service counts it.
const CLAIM: u64 = 10 * 60;

/// Default hourly allowance for starts that end without a report.
const CEILING: NonZeroUsize = NonZeroUsize::MIN.saturating_add(5);
const HOUR: u64 = 60 * 60;

/// How long a claimable card sits taken by nobody before it is a stall: a day, so a card that
/// waits while the session is down overnight is not one.
const AGE: u64 = 24 * 60 * 60;

/// How old the newest copy of the store may be before the pass asks for another: a day.
const COPY: u64 = 24 * 60 * 60;

#[derive(clap::Args)]
#[command(group(clap::ArgGroup::new("mode").required(true).args(["once", "loop"])))]
pub struct RunArgs {
    /// One pass, then exit.
    #[arg(long)]
    once: bool,
    /// Repeat passes until interrupted. Read each account's weekly usage gauge before starts.
    #[arg(long = "loop", id = "loop", requires_all = ["every", "key", "lanes", "settings"])]
    loop_mode: bool,
    /// Seconds between pass starts.
    #[arg(long, requires = "loop", value_parser = clap::value_parser!(u64).range(1..))]
    every: Option<u64>,
    /// Signing key file used for token renewal before each pass.
    #[arg(long, requires = "loop")]
    key: Option<PathBuf>,
    /// Lane table file, in the same format as cm epoch apply.
    #[arg(long, requires = "loop")]
    lanes: Option<PathBuf>,
    /// TOML runner settings with harness commands, lane directories and hourly ceilings.
    ///
    /// To allow starts past a weekly ceiling until the reset, set
    /// push_through = [{ account = "codex", until = "<RFC 3339 reset time>" }].
    /// Account names are codex and claude:<profile>.
    #[arg(long, requires = "loop")]
    settings: Option<PathBuf>,
    /// A checkout of the card's repository, where the ship script reads commits. Without it
    /// the pass works no script lane.
    #[arg(long, conflicts_with = "loop")]
    checkout: Option<PathBuf>,
    /// Every duty but the script lanes, given a checkout or not.
    #[arg(long, conflicts_with = "loop")]
    no_ship: bool,
}

pub async fn run(ctx: &Ctx, args: RunArgs) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    if args.loop_mode {
        let (Some(every), Some(key), Some(lanes), Some(settings)) =
            (args.every, args.key, args.lanes, args.settings)
        else {
            return Err(Error::Input(
                "--loop requires --every, --key, --lanes and --settings".to_owned(),
            ));
        };
        return repeat::run(ctx, epoch, every, &key, &lanes, &settings).await;
    }
    pass(
        ctx,
        epoch,
        Mode::Once {
            checkout: args.checkout.as_deref(),
            no_ship: args.no_ship,
        },
    )
    .await
}

enum Mode<'a> {
    Once {
        checkout: Option<&'a Path>,
        no_ship: bool,
    },
    Loop(repeat::Pass<'a>),
}

impl Mode<'_> {
    async fn interrupted(&mut self) -> bool {
        match self {
            Self::Once { .. } => false,
            Self::Loop(pass) => pass.interrupted().await,
        }
    }
}

async fn pass(ctx: &Ctx, epoch: &Id, mut mode: Mode<'_>) -> Result<(), Error> {
    let now = crate::tokens::now();
    let mut failed: Vec<&str> = Vec::new();
    let mut fail = |duty: &'static str, error: Error| {
        eprintln!("cm run: {duty}: {error}");
        failed.push(duty);
    };
    let read = async { call!(with(epoch, "run")?, get_demand, epoch.as_str()) };
    let demand = match read.await {
        Ok(demand) => Some(demand),
        Err(error) => {
            fail("demand", error);
            None
        }
    };
    if mode.interrupted().await {
        return Ok(());
    }
    // The events once, after the demand: a write that lands between the two can only lower a
    // count or hold a stall back.
    let events = match &demand {
        Some(_) => {
            let read = async {
                call!(
                    with(epoch, "read")?,
                    list_events,
                    epoch.as_str(),
                    None,
                    None
                )
            };
            read.await.map_err(|e| e.to_string())
        }
        None => Err("the demand could not be read".to_owned()),
    };
    let unread = |why: &String| Error::Input(format!("the events could not be read: {why}"));
    let lanes = demand.as_ref().map_or(&[][..], |d| d.lanes.as_slice());
    let mut faulted = Vec::new();
    match (&demand, &events) {
        (None, _) => {
            if let Mode::Loop(pass) = &mut mode {
                pass.unread();
            }
            fail("faults", unread(&"the demand could not be read".to_owned()));
            fail("stalls", unread(&"the demand could not be read".to_owned()));
        }
        (Some(_), Err(why)) => match &mut mode {
            Mode::Once { .. } => {
                starts(ctx, epoch, lanes, None, now).await?;
                fail("demand", unread(why));
                fail("faults", unread(why));
                fail("stalls", unread(why));
            }
            Mode::Loop(pass) => {
                let why = unread(why);
                if pass.interrupted().await {
                    fail("demand", why);
                    return Ok(());
                }
                pass.events_unread(lanes, &why.to_string(), now);
            }
        },
        (Some(_), Ok(events)) => match &mut mode {
            Mode::Once { .. } => {
                starts(ctx, epoch, lanes, Some(events), now).await?;
                if let Err(error) =
                    faults(ctx, epoch, lanes, &events.entries, now, &mut faulted).await
                {
                    fail("faults", error);
                }
                if let Err(error) = stalls(ctx, epoch, lanes, &events.entries, &faulted, now).await
                {
                    fail("stalls", error);
                }
            }
            Mode::Loop(pass) => {
                if let Err(error) = pass.work(ctx, epoch, lanes, events, now).await {
                    fail("stalls", error);
                }
            }
        },
    }
    if mode.interrupted().await {
        return Ok(());
    }
    if let Err(error) = copy(ctx, epoch).await {
        fail("copy", error);
    }
    if let Mode::Once { checkout, no_ship } = mode {
        let ship = lanes.iter().find(|l| same(&l.lane, SHIP));
        let room = ship.is_some_and(|l| l.capacity_left.unwrap_or(0) >= 1)
            && !faulted.iter().any(|fault| same(&fault.lane, SHIP));
        match (no_ship, checkout, &demand, ship) {
            (true, _, _, _) => {}
            (false, None, _, _) => println!("no --checkout: the pass works no script lane"),
            (false, Some(_), None, _) => {
                fail("ship", unread(&"the demand could not be read".to_owned()))
            }
            (false, Some(_), Some(_), Some(lane)) if !lane.claimable.is_empty() && !room => {
                println!("{SHIP}: no room on the lane");
            }
            (false, Some(dir), Some(_), Some(lane)) if !lane.claimable.is_empty() => {
                if let Err(error) = shipped(ctx, epoch, dir).await {
                    fail("ship", error);
                }
            }
            (false, Some(_), Some(_), _) => println!("{SHIP}: nothing claimable"),
        }
    } else {
        // The loop already printed each failed duty and can try again next pass.
        return Ok(());
    }
    match failed.is_empty() {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "the pass ran every duty it could, and these failed: {}",
            failed.join(", ")
        ))),
    }
}

fn started_on<'a>(
    events: &'a [types::Logged],
    lane: &'a str,
) -> impl DoubleEndedIterator<Item = &'a types::Logged> {
    events.iter().filter(move |e| {
        e.verb == types::VerbWord::Start && e.lane.as_deref().is_some_and(|l| same(l, lane))
    })
}

fn model(lane: &types::LaneDemand) -> bool {
    lane.capacity_left.is_some() && !same(&lane.lane, SHIP)
}

/// Starts without a named claim can take any of the cards at the front of demand.
fn candidates(lane: &types::LaneDemand, pending: usize) -> (&[String], &[String]) {
    let wanted = lane
        .claimable
        .len()
        .min(lane.capacity_left.unwrap_or(0) as usize);
    let pending = pending.min(lane.claimable.len());
    (
        &lane.claimable[..pending],
        &lane.claimable[pending..wanted.max(pending)],
    )
}

async fn starts(
    ctx: &Ctx,
    epoch: &Id,
    lanes: &[types::LaneDemand],
    events: Option<&types::Events>,
    now: u64,
) -> Result<(), Error> {
    let mut history = events.map(|events| History::read(&events.entries));
    for lane in lanes.iter().filter(|lane| model(lane)) {
        let cards = match (events, &mut history) {
            (Some(events), Some(history)) => {
                let (_, cards) = candidates(lane, history.pending(&events.entries, lane, now));
                if !cards.is_empty() {
                    history.resolve_leases(epoch, &lane.lane, events, now).await;
                }
                let slots = history
                    .budget(&events.entries, &lane.lane, now, CEILING)
                    .slots();
                &cards[..cards.len().min(slots)]
            }
            _ => &[][..],
        };
        let row = serde_json::json!({"lane": lane.lane, "start": cards.len(), "cards": cards});
        ctx.show(&row, || {
            let names: Vec<&str> = cards.iter().map(|c| c.as_str()).collect();
            format!(
                "{}: start {} for {}",
                lane.lane,
                cards.len(),
                names.join(" ")
            )
        })?;
    }
    Ok(())
}

/// One lane's or one card's call: a refusal about that one is printed and the duty goes on to
/// the next; one about the whole epoch fails the duty. Its answer, if it had one.
fn alone<T>(what: &str, sent: Result<T, Error>) -> Result<Option<T>, Error> {
    use types::ProblemPlainCode as Code;
    let whole = |problem: &types::Problem| {
        let codes = [
            Code::EpochClosed,
            Code::NoSuchEpoch,
            Code::WrongEpoch,
            Code::WrongScope,
        ];
        matches!(problem, types::Problem::Plain(p) if codes.contains(&p.code))
    };
    match sent {
        Ok(answer) => Ok(Some(answer)),
        Err(Error::Refused(problem)) if !whole(&problem) => {
            eprintln!("cm run: {what}: refused {problem}");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

struct LaneFault {
    lane: String,
    reason: String,
}

fn last_fault<'a>(events: &'a [types::Logged], lane: &str) -> Option<(usize, &'a str)> {
    events
        .iter()
        .enumerate()
        .rev()
        .find_map(|(index, row)| match &row.event {
            Some(types::EventView::FileView(file))
                if matches!(&file.filing,
                    types::FilingView::FaultFiling(fault) if same(&fault.lane, lane)) =>
            {
                Some((index, file.reason.as_str()))
            }
            _ => None,
        })
}

/// Duty 3, from the events alone: after the lane's newest fault, its starts newest first. A
/// start whose launch made a claim ends the walk; one under ten minutes old neither counts
/// nor ends it. Three counted pause the lane with a fault, so the three the last fault
/// answered, and starts still inside their ten minutes, never file another.
async fn faults(
    ctx: &Ctx,
    epoch: &Id,
    lanes: &[types::LaneDemand],
    events: &[types::Logged],
    now: u64,
    faulted: &mut Vec<LaneFault>,
) -> Result<(), Error> {
    let claimed: Vec<&str> = events
        .iter()
        .filter_map(|e| match &e.event {
            Some(types::EventView::ClaimEvent(claim)) => Some(claim.launch.as_str()),
            _ => None,
        })
        .collect();
    let first_new = faulted.len();
    for lane in lanes.iter().filter(|l| l.capacity_left.is_some()) {
        let lane = &lane.lane;
        if faulted.iter().any(|fault| same(&fault.lane, lane)) {
            continue;
        }
        let after = &events[last_fault(events, lane).map_or(0, |(index, _)| index + 1)..];
        let unclaimed = started_on(after, lane)
            .rev()
            .take_while(|e| {
                let launch = e.launch.as_deref().unwrap_or_default();
                !claimed.iter().any(|c| same(c, launch))
            })
            .filter(|e| now.saturating_sub(e.at) >= CLAIM)
            .count();
        if unclaimed < DEAD {
            continue;
        }
        faulted.push(LaneFault {
            lane: lane.clone(),
            reason: format!("{DEAD} starts in a row on {lane} made no claim within ten minutes"),
        });
    }
    // Hold all lanes whose faults we found, even if a filing fails halfway through.
    for LaneFault { lane, reason } in &faulted[first_new..] {
        let body = types::Reason {
            reason: reason.clone(),
        };
        let sent = call!(
            with(epoch, "run")?,
            report_fault,
            epoch.as_str(),
            lane,
            &body
        );
        if let Some(written) = alone(&format!("the fault on {lane}"), sent)? {
            ctx.answer(&written)?;
        }
    }
    Ok(())
}

/// Duty 5: a claimable card that has sat on a lane, taken by nobody, past the age limit files
/// one bug card on `owner`. It has been claimable since the epoch's newest write, or since its
/// lapsed lease ended if that is later: with no write since, the epoch is the one the demand
/// read. A card that was held is read, and a write in its history newer than the events counts
/// too. A claim and release after the last read cannot be seen: the stall's write carries no
/// age the service checks. It cannot see one stuck lane in an otherwise busy epoch. A person's
/// lane, and a lane this pass faulted, are never stalled.
async fn stalls(
    ctx: &Ctx,
    epoch: &Id,
    lanes: &[types::LaneDemand],
    events: &[types::Logged],
    faulted: &[LaneFault],
    now: u64,
) -> Result<(), Error> {
    let newest = wait::newest_write(events);
    if now.saturating_sub(newest) <= AGE {
        return Ok(());
    }
    let held: Vec<&str> = events
        .iter()
        .filter_map(|e| match &e.receipt {
            Some(types::Receipt::ClaimedCard(claimed)) => Some(claimed.card.as_str()),
            _ => None,
        })
        .collect();
    let worked = lanes.iter().filter(|l| {
        l.capacity_left.is_some() && !faulted.iter().any(|fault| same(&fault.lane, &l.lane))
    });
    let history = History::read(events);
    for lane in worked {
        let (pending, _) = candidates(lane, history.pending(events, lane, now));
        for card in &lane.claimable[pending.len()..] {
            let mut since = newest;
            if held.iter().any(|h| same(h, card)) {
                let view = call!(with(epoch, "read")?, get_card, epoch.as_str(), card);
                let Some(view) = alone(&format!("the card {card}"), view)? else {
                    continue;
                };
                let wrote = view
                    .history
                    .iter()
                    .filter(|e| e.verb != types::VerbWord::Start);
                since = since.max(wrote.map(|e| e.at).max().unwrap_or(0));
                if let types::StateView::ClaimView(claim) = &view.detail.standing {
                    since = since.max(claim.lease_until.unwrap_or(0));
                }
            }
            if now.saturating_sub(since) <= AGE {
                continue;
            }
            file_stall(ctx, epoch, &lane.lane, card, since).await?;
        }
    }
    Ok(())
}

async fn file_stall(
    ctx: &Ctx,
    epoch: &Id,
    lane: &str,
    card: &str,
    since: u64,
) -> Result<bool, Error> {
    let body = types::StallBody {
        card: card.to_owned(),
        reason: format!(
            "{card} has sat claimable on {lane}, taken by nobody, since {}, past the age limit of a day",
            stamp(since)
        ),
    };
    let sent = call!(
        with(epoch, "run")?,
        report_stall,
        epoch.as_str(),
        lane,
        &body
    );
    match alone(&format!("the stall of {card}"), sent)? {
        Some(written) => {
            ctx.answer(&written)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Duty 6: the daily copy, when the newest is older than a day or there is none.
async fn copy(ctx: &Ctx, epoch: &Id) -> Result<(), Error> {
    let health = call!(api::client(None)?, get_health)?;
    if health.copy_age.is_some_and(|age| age <= COPY) {
        return Ok(());
    }
    ctx.answer(&call!(with(epoch, "run")?, write_copy)?)
}

/// Duty 4, the script lane: a start, a claim on the `ship` lane, the ship script, its report.
async fn shipped(ctx: &Ctx, epoch: &Id, dir: &Path) -> Result<(), Error> {
    let lane: Id = SHIP.parse().map_err(Error::Input)?;
    let launch = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    // The start is sent with the claim's patience, under the one launch the claim carries.
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    api::patiently(|| {
        let (run, epoch, body) = (with(epoch, "run")?, epoch.clone(), body.clone());
        Ok(async move { call!(run, record_start, epoch.as_str(), SHIP, &body) })
    })
    .await?;
    let body = types::ClaimBody {
        base: None,
        card: None,
        launch: launch.to_string(),
    };
    let reply = api::patiently(|| {
        let (ship, epoch, body) = (with(epoch, SHIP)?, epoch.clone(), body.clone());
        Ok(async move { call!(ship, claim, epoch.as_str(), SHIP, &body) })
    })
    .await;
    let claimed = match reply {
        Ok(types::ClaimReply::Claimed(claimed)) => claimed,
        Ok(types::ClaimReply::Capped(capped)) => {
            println!(
                "{SHIP}: only cards at their attempt cap, filed {}",
                capped.bugs.join(" ")
            );
            return Ok(());
        }
        Err(Error::Refused(types::Problem::Plain(p)))
            if p.code == types::ProblemPlainCode::NothingClaimable =>
        {
            println!("{SHIP}: nothing claimable");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    println!("{SHIP}: claimed {} as launch {launch}", claimed.card);
    let held = Held::Bare {
        epoch: epoch.clone(),
        lane,
        claim: claimed.claim.clone(),
    };
    let named = match claimed.card_kind {
        types::CardKind::Ship => ship::Named::read(&claimed),
        kind => Err(format!("the claim is a {kind} card's, not a ship gate's")),
    };
    let end = match named {
        Ok(named) => {
            let pass = ship::Pass::start(epoch, &held, &claimed.card, named, dir).await;
            match pass {
                Ok(pass) => pass.run().await,
                Err(error) => Err(error),
            }
        }
        Err(why) => Ok(End::Release(why)),
    };
    let end = end.unwrap_or_else(|error| End::Release(format!("the ship script failed: {error}")));
    let verdict = |verdict, findings, merge: Option<String>| {
        work::judged(&held, verdict, findings, merge, None, None).map(Report::result)
    };
    let (report, stop) = match end {
        End::Accept(merge) => (
            verdict(
                types::VerdictWord::Accept,
                Vec::new(),
                Some(merge.to_string()),
            )?,
            None,
        ),
        End::Fix(why) => {
            let finding = types::FindingBody {
                row: "new".to_owned(),
                text: why,
            };
            (verdict(types::VerdictWord::Fix, vec![finding], None)?, None)
        }
        End::Ask(why) => (Report::Ask { body: closing(why) }, None),
        End::Release(why) => (
            Report::Release {
                body: closing(why.clone()),
            },
            Some((why, false)),
        ),
        End::NoQueue(why) => (
            Report::Release {
                body: closing(why.clone()),
            },
            Some((why, true)),
        ),
    };
    // No queue: the fault goes first, so a pass that dies after it still leaves the lane
    // paused, and the release after it makes the gate claimable again.
    let filed = match &stop {
        Some((why, true)) => {
            let body = types::Reason {
                reason: why.clone(),
            };
            let sent = call!(
                with(epoch, "run")?,
                report_fault,
                epoch.as_str(),
                SHIP,
                &body
            );
            sent.map_err(|e| format!("; the fault on {SHIP} was not filed: {e}"))
                .and_then(|written| ctx.answer(&written).map_err(|e| format!("; {e}")))
        }
        _ => Ok(()),
    };
    ctx.answer(&work::deliver(&held, Signer::Lane, report).await?)?;
    match stop {
        None => Ok(()),
        Some((why, _)) => Err(Error::Input(format!(
            "the claim was given back: {why}{}",
            filed.err().unwrap_or_default()
        ))),
    }
}

fn closing(reason: String) -> types::Closing {
    types::Closing {
        reason,
        usage: None,
    }
}

/// A time in seconds since 1970, as the forge writes one, `2026-12-09T10:00:00Z`.
fn stamp(at: u64) -> String {
    let (day, rest) = (i64::try_from(at / 86_400).unwrap_or(0), at % 86_400);
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_time_is_written_as_the_forge_writes_one() {
        assert_eq!(super::stamp(1_796_810_400), "2026-12-09T10:00:00Z");
        assert_eq!(super::stamp(951_782_400), "2000-02-29T00:00:00Z");
    }
}
