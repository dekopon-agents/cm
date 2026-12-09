//! `cm run --once`: one pass of the runner's duties, then exit. It says how many workers each
//! model lane wants, files faults and stalls, asks for the daily copy, and works the script
//! lanes last, because the ship script can wait two hours. One duty's failure does not stop
//! the others: the pass runs every duty it can and exits non-zero naming each that failed.

mod forge;
mod ship;

use std::path::{Path, PathBuf};

use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::id::Id;
use crate::plan::{call, with};
use crate::work::{self, Held, Report, Signer};
use ship::End;

/// The one script lane 0.1.0 has.
const SHIP: &str = "ship";

/// A run of starts that made no claim and pauses a lane: three in a row.
const DEAD: u32 = 3;

/// How long a claimable card sits taken by nobody before it is a stall: a day, so a card that
/// waits while the session is down overnight is not one.
const AGE: u64 = 24 * 60 * 60;

/// How old the newest copy of the store may be before the pass asks for another: a day.
const COPY: u64 = 24 * 60 * 60;

#[derive(clap::Args)]
pub struct RunArgs {
    /// One pass, then exit. The only mode in 0.1.0.
    #[arg(long, required = true)]
    once: bool,
    /// A checkout of the card's repository, where the ship script reads commits. Without it
    /// the pass works no script lane.
    #[arg(long)]
    checkout: Option<PathBuf>,
    /// Every duty but the script lanes, given a checkout or not.
    #[arg(long)]
    no_ship: bool,
}

pub async fn run(ctx: &Ctx, args: RunArgs) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    let mut failed: Vec<&str> = Vec::new();
    let mut fail = |duty: &'static str, error: Error| {
        eprintln!("cm run: {duty}: {error}");
        failed.push(duty);
    };
    let read = async { call!(with(epoch, "run")?, get_demand, epoch.as_str()) };
    let demand = match read.await {
        Ok(demand) => {
            starts(ctx, &demand)?;
            Some(demand)
        }
        Err(error) => {
            fail("demand", error);
            None
        }
    };
    let lanes = demand.as_ref().map_or(&[][..], |d| d.lanes.as_slice());
    let missing = || Error::Input("the demand could not be read".to_owned());
    match demand.as_ref() {
        Some(_) => {
            if let Err(error) = faults(ctx, epoch, lanes).await {
                fail("faults", error);
            }
            if let Err(error) = stalls(ctx, epoch, lanes).await {
                fail("stalls", error);
            }
        }
        None => {
            fail("faults", missing());
            fail("stalls", missing());
        }
    }
    if let Err(error) = copy(ctx, epoch).await {
        fail("copy", error);
    }
    let ship = lanes.iter().find(|l| l.lane == SHIP);
    match (args.no_ship, &args.checkout, &demand, ship) {
        (true, _, _, _) => {}
        (false, None, _, _) => println!("no --checkout: the pass works no script lane"),
        (false, Some(_), None, _) => fail("ship", missing()),
        (false, Some(dir), Some(_), Some(lane)) if !lane.claimable.is_empty() => {
            if let Err(error) = shipped(ctx, epoch, dir).await {
                fail("ship", error);
            }
        }
        (false, Some(_), Some(_), _) => println!("{SHIP}: nothing claimable"),
    }
    match failed.is_empty() {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "the pass ran every duty it could, and these failed: {}",
            failed.join(", ")
        ))),
    }
}

/// Duty 1: per model lane, how many workers to start and for which cards: the smaller of the
/// claimable cards and the capacity left, less the starts not yet claimed. A person's lane has
/// no capacity, and the script lane is the pass's own.
fn starts(ctx: &Ctx, demand: &types::Demand) -> Result<(), Error> {
    for lane in &demand.lanes {
        let Some(left) = lane.capacity_left.filter(|_| lane.lane != SHIP) else {
            continue;
        };
        let pending = usize::try_from(lane.starts_pending).unwrap_or(usize::MAX);
        let wanted = lane
            .claimable
            .len()
            .min(usize::try_from(left).unwrap_or(usize::MAX));
        let cards: Vec<&String> = lane
            .claimable
            .iter()
            .skip(pending)
            .take(wanted.saturating_sub(pending))
            .collect();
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

/// Duty 3: three starts in a row that made no claim, as the demand counts them, pause the lane
/// with a fault, once three of them came after the lane's newest fault: so a fault is filed
/// once, and again only after three more starts fail once its bug card has shipped.
async fn faults(ctx: &Ctx, epoch: &Id, lanes: &[types::LaneDemand]) -> Result<(), Error> {
    let dead: Vec<&types::LaneDemand> = lanes
        .iter()
        .filter(|l| l.capacity_left.is_some() && l.starts_unclaimed >= DEAD)
        .collect();
    if dead.is_empty() {
        return Ok(());
    }
    let events = call!(
        with(epoch, "read")?,
        list_events,
        epoch.as_str(),
        None,
        None
    )?;
    for lane in dead {
        let since = events.entries.iter().rposition(|e| match &e.event {
            Some(types::EventView::FileView(file)) => matches!(&file.filing,
                types::FilingView::FaultFiling(f) if f.lane == lane.lane),
            _ => false,
        });
        let after = events.entries.iter().skip(since.map_or(0, |at| at + 1));
        let starts = after
            .filter(|e| e.verb == types::VerbWord::Start && e.lane.as_deref() == Some(&lane.lane));
        if starts.count() < DEAD as usize {
            continue;
        }
        let body = types::Reason {
            reason: format!(
                "{DEAD} starts in a row on {} made no claim within ten minutes",
                lane.lane
            ),
        };
        let written = call!(
            with(epoch, "run")?,
            report_fault,
            epoch.as_str(),
            &lane.lane,
            &body
        )?;
        ctx.answer(&written)?;
    }
    Ok(())
}

/// When a card last changed or could have become claimable: the newest event about it, about
/// a card it relies on, or about its preflight card; for a preflight, the same of its subject.
async fn since(read: &api::Client, epoch: &Id, card: &str) -> Result<u64, Error> {
    let view = call!(read, get_card, epoch.as_str(), card)?;
    let newest = |view: &types::CardView| view.history.iter().map(|h| h.at).max().unwrap_or(0);
    let mut at = newest(&view);
    let mut others: Vec<String> = Vec::new();
    let mut add = |role: &types::RoleView| {
        if let types::RoleView::WorkView(work) = role {
            others.extend(work.preflight.clone());
            let named = work.relies_on.iter().filter_map(|pin| {
                let id = pin.reference.split_once(":card/")?.1;
                Some(id.split('@').next()?.to_owned())
            });
            others.extend(named);
        }
    };
    add(&view.detail.role);
    if let (types::RoleView::PreflightView(_), Some(subject)) =
        (&view.detail.role, &view.line.subject)
    {
        let subject = call!(read, get_card, epoch.as_str(), subject)?;
        at = at.max(newest(&subject));
        add(&subject.detail.role);
    }
    for other in others {
        at = at.max(newest(&call!(read, get_card, epoch.as_str(), &other)?));
    }
    Ok(at)
}

/// Duty 5: a claimable card that has sat on a lane, taken by nobody, past the age limit files
/// one bug card on `owner`. Its reason names when the card last changed, so a second pass
/// sends the same request, which files nothing more. A person's lane is never stalled.
async fn stalls(ctx: &Ctx, epoch: &Id, lanes: &[types::LaneDemand]) -> Result<(), Error> {
    let now = crate::tokens::now();
    let worked = lanes.iter().filter(|l| l.capacity_left.is_some());
    let cards: Vec<(&str, &str)> = worked
        .flat_map(|l| {
            l.claimable
                .iter()
                .map(move |c| (l.lane.as_str(), c.as_str()))
        })
        .collect();
    if cards.is_empty() {
        return Ok(());
    }
    let read = with(epoch, "read")?;
    for (lane, card) in cards {
        let at = since(&read, epoch, card).await?;
        if now.saturating_sub(at) <= AGE {
            continue;
        }
        let body = types::StallBody {
            card: card.to_owned(),
            reason: format!(
                "{card} has sat claimable on {lane}, taken by nobody, since {}, past the age limit of a day",
                forge::stamp(at)
            ),
        };
        let written = call!(
            with(epoch, "run")?,
            report_stall,
            epoch.as_str(),
            lane,
            &body
        )?;
        ctx.answer(&written)?;
    }
    Ok(())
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
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    call!(
        with(epoch, "run")?,
        record_start,
        epoch.as_str(),
        SHIP,
        &body
    )?;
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
    ctx.answer(&work::deliver(&held, Signer::Lane, report).await?)?;
    let Some((why, fault)) = stop else {
        return Ok(());
    };
    if fault {
        let body = types::Reason {
            reason: why.clone(),
        };
        ctx.answer(&call!(
            with(epoch, "run")?,
            report_fault,
            epoch.as_str(),
            SHIP,
            &body
        )?)?;
    }
    Err(Error::Input(format!("the claim was given back: {why}")))
}

fn closing(reason: String) -> types::Closing {
    types::Closing {
        reason,
        usage: None,
    }
}
