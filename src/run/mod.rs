//! One pass of starts, faults, stalls and the daily copy. A one-off pass prints
//! counts and optionally works the ship lane. The standing loop also archives old work.

pub(crate) mod blocked;
pub(crate) mod forge;
mod gauge;
mod history;
pub(crate) mod instructions;
pub(crate) mod logging;
mod login;
pub(crate) mod motorcade;
pub(crate) mod operator;
mod refusal;
mod release;
mod repeat;
mod reviews;
mod setup;
mod ship;
mod stuck;
mod traces;
mod wait;

pub(crate) use gauge::Account;
pub(crate) use login::Logins;
pub(crate) use refusal::Watch;
pub(crate) use release::Version;
pub(crate) use repeat::{
    AdjudicateWorker, CheckDraft, WorkerPlan, absolute_or_remote, clobbers, has_inline_credentials,
    manual, prices, read_lanes, review_plan, usage,
};
pub(crate) use setup::wait_for_claims;
pub(crate) use ship::landing;
pub(crate) use ship::{CONFLICT, MINUTES, Merged, commit_tree, machine_wait, merged_with, minute};
pub(crate) use stuck::Stuck;
pub(crate) use wait::Status;

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tracing::Instrument;

use crate::api::{self, types};
use crate::config::Config;
use crate::error::Error;
use crate::id::{Id, same};
use crate::origins::Origins;
use crate::plan::{call, with};
use crate::setup::Stage;
use crate::telemetry::{self, Launch, Start};
use crate::work::{self, Held, Report};
use crate::{Ctx, Out};
use ship::End;

/// The one script lane 0.1.0 has. It judges ship gates and check gates.
pub(crate) const SHIP: &str = "ship";
const TRIAGE: &str = "triage";

/// The gate before any review: the script's word on the required checks.
pub(crate) const CHECK: &str = "check";

/// Marks the loop's already configured child, bound to the recorded launch it was given.
pub(crate) const RUN_WORKER_LAUNCH: &str = "CM_RUN_WORKER_LAUNCH";

/// A run of starts that made no claim and pauses a lane: three in a row.
const DEAD: usize = 3;

/// The `actor` of a start the loop recorded: the name of the token it signs with.
const RUN: &str = "run";

/// How long a start has to claim before it counts as one that made none: ten minutes, as the
/// service counts it.
const CLAIM: u64 = 10 * 60;

/// The default seconds from one of the loop's passes to the next.
const EVERY: u64 = 60;

/// The default hourly limit per lane.
const DEFAULT_CEILING: usize = 6;
const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

/// How long a claimable card sits taken by nobody before it is a stall: a day, so a card that
/// waits while the session is down overnight is not one.
const AGE: u64 = DAY;

/// How old the newest copy of the store may be before the pass asks for another: a day.
const COPY: u64 = DAY;

/// The API checks the run token's week on its own clock. Allow for a fast loop clock.
const ARCHIVE_AGE: u64 = 7 * DAY + 2 * 60;

#[derive(clap::Args)]
#[command(
    group = clap::ArgGroup::new("mode").required(true).args(["once", "loop"]),
    override_usage = "cm run --once [OPTIONS]\n       cm run --loop --key <KEY> [--check] [OPTIONS]"
)]
pub struct RunArgs {
    /// One pass, then exit. With --json, print one JSON object per line on stdout
    /// for each model lane and each receipt. Status messages go to stderr.
    #[arg(long)]
    once: bool,
    /// Repeat passes until interrupted.
    /// Use read to list logins and run to request admission for each job.
    /// Each full pass fetches planning main and uses run to register new card files.
    /// The API reads the head and file from GitHub. See cm board for files needing attention.
    /// Once a day, archive eligible cards that finished more than a week ago.
    ///
    /// SIGTERM: starts nothing new, sees running work through, then exits; that can take an
    /// hour or more. A second SIGTERM, or Ctrl-C, exits now and leaves the work running with
    /// nobody renewing its tokens.
    ///
    /// To put the cards the owner names before everything else, use cm motorcade --card <CARD>.
    /// Only the owner calls one.
    ///
    /// Logs to stderr at info by default. Use RUST_LOG=cm=debug cm run --loop … for
    /// API timings, demand, gauges and why pending starts or capacity prevented a launch.
    #[arg(long = "loop", id = "loop", requires = "key")]
    pub(crate) loop_mode: bool,
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "", value_parser = moved)]
    #[expect(dead_code, reason = "every value is refused")]
    card: Vec<Infallible>,
    /// Between passes, at most every ten minutes, update Homebrew, upgrade
    /// dekopon-agents/tap/cm alone and continue as its version if that is newer.
    ///
    /// An epoch has at most one such loop on a machine, and a second is refused at start. Needs
    /// brew on PATH and cm installed with brew install dekopon-agents/tap/cm. A pinned
    /// formula, a version that is not newer, one that fails cm api check or --check with these
    /// arguments and a Homebrew that fails each keep the running version, with the reason
    /// logged once. A restart checks a version this loop has not run the same way, and goes
    /// back to the last that worked. Without this option the loop and its agents keep the
    /// version they started with.
    #[arg(long, requires = "loop")]
    refresh_from_brew: bool,
    /// With --loop only, check the arguments, key, settings and lanes as a start does,
    /// print what this cm refuses and exit. Starts no work and writes nothing.
    /// Lists release-each rows and reads their deploy pin files through gh to warn about
    /// uncovered pins. For example, cm run --loop --key signing.pem --check.
    #[arg(long, requires = "loop", conflicts_with = "once")]
    pub(crate) check: bool,
    #[arg(long, hide = true, num_args = 0..=1, default_missing_value = "", value_parser = replaced)]
    #[expect(dead_code, reason = "every value is refused")]
    reload_from: Option<Infallible>,
    /// Seconds between pass starts [default: 60]. An agent exit can start the next pass
    /// early. An event can bring just the next dispatch forward. Dispatches
    /// start at least 10 seconds apart, even with a smaller value.
    #[arg(long, requires = "loop", value_parser = clap::value_parser!(u64).range(1..))]
    every: Option<u64>,
    /// Signing key file used for token renewal before each pass.
    #[arg(long, requires = "loop")]
    key: Option<PathBuf>,
    /// Lane table file, in the same format as cm epoch apply. Defaults to the user's cm config or
    /// lanes.toml beside it. It must be in a Git checkout of
    /// the card files' repository, with an origin: cm reads each card's repository from there.
    #[arg(long, requires = "loop")]
    lanes: Option<PathBuf>,
    /// TOML runner settings file with harness commands and prices. With --loop it defaults to
    /// the user's cm config or settings.toml beside it.
    ///
    /// Every model lane in the lane table runs, and ship, with no table here. Beside this file cm
    /// keeps each lane's clones in trees.noindex/<lane> and logs in logs/<lane>, and each
    /// adjudication reader's sessions and logs in adjudicate/sessions and adjudicate/logs.
    ///
    /// The API chooses each login in provider-wide order, including for adjudication.
    /// Use cm quota account list (read) and cm quota set (admin) for order and reserves.
    ///
    /// Set ceiling under [lanes.<name>] to limit that lane's wasted starts per hour, or under
    /// [run] for every lane (default: 6). ceiling = 0 under [lanes.<name>] pauses that lane: it
    /// starts nothing, and its running agents finish.
    ///
    /// Set `spend_limit_usd` under `[run]` to hold all starts at that amount until `cm spend reset`.
    ///
    /// Set `idle_minutes` under `[run]` (default: 60) for how long a lane may have nothing
    /// claimable and nothing working before the loop says `cm run: idle: <lane>` once.
    ///
    /// Set [adjudicate] with skill and [adjudicate.epochs.<epoch>] to start a
    /// reader for each yield; [run] adjudicate_tries (default: 2) stalls before
    /// the loop escalates the yield itself.
    ///
    /// Set [preceptor] with prompt, harness, model, effort, lanes and per_day to
    /// start one paid reader at a time after other starts. See cm forecast list.
    ///
    /// Each ship clones its gate's repository.
    /// The ship lane judges a lane's check gate too, before its reviews: accept once the required
    /// checks pass, fix naming those that fail again after one re-run. It merges nothing. A
    /// check holds one of the lane's slots while CI runs. The loop runs no other script lane.
    ///
    /// cm clones owner/name from git@github.com:owner/name.git. For a repository that lives
    /// somewhere else, set [repositories] "owner/name" = "<its address or absolute path>".
    ///
    /// If a repository is slow to clone, name a copy of it on this machine:
    /// [references] "owner/name" = "/path/to/checkout".
    /// Clones take what they can from the copy and keep their own objects.
    ///
    /// To land a repository's reviewed cards as one commit on main instead of through a merge
    /// queue, commit .cm-direct.toml to its main, with repository = "owner/name" and, to wait for
    /// runs on that commit, workflows = ["CI"]; direct_wait_minutes under [lanes.ship] bounds the
    /// wait (default: 45). For a queued repository, set summary under
    /// [lanes.ship.repositories."owner/name"] to the check whose failure reports other jobs.
    /// With --once, only ship settings apply.
    ///
    /// Give each asset its own [release.<name>] with repository, every, workflow, tag_prefix,
    /// card_prefix and jobs. Set floor to change its CI artifact name, or bump = "minor" (or
    /// "patch") in its place to cut at once with that bump, waiting for no CI. With
    /// webhook_file, tell = "failures" posts only what failed. Add chart_tag_prefix
    /// for a chart and [release.<name>.deploy] to configure deployment. After a deploy that
    /// merged and failed, nothing more is deployed until that table says past = "X.Y.Z", the
    /// version that failed. Set paths, such as
    /// ["src/", "!docs/"], to count and release only commits that change those path prefixes;
    /// a leading ! excludes one. Set also_counts, such as ["dependabot/cargo/"], to count pull
    /// requests merged from branches that start with those too, as the cards' are.
    ///
    /// If no OTLP trace or common endpoint is set in the environment, [telemetry] can
    /// supply traces_endpoint and an optional headers_file (mode 0600, one Name=value per line).
    #[arg(long)]
    settings: Option<PathBuf>,
    /// A checkout of the card's repository, where the ship script reads commits. Without it
    /// the pass works no script lane. Also accepts --checkout.
    #[arg(long, conflicts_with_all = ["loop", "checkout"])]
    worktree: Option<PathBuf>,
    #[arg(long, hide = true, conflicts_with = "loop")]
    checkout: Option<PathBuf>,
    /// Every duty but the script lanes, given a checkout or not.
    #[arg(long, conflicts_with = "loop")]
    no_ship: bool,
}

fn replaced(_checkout: &str) -> Result<Infallible, &'static str> {
    Err("--refresh-from-brew replaces --reload-from: \
         it takes each new release from Homebrew and needs no checkout")
}

fn moved(_card: &str) -> Result<Infallible, &'static str> {
    Err(
        "--loop no longer takes --card: cm motorcade --card <CARD> --word \"<what the owner said>\" \
         drives named cards, and only the owner calls one",
    )
}

/// What a loop reads and how often, by either command.
#[derive(clap::Args)]
pub(crate) struct LoopInputs {
    /// Seconds between pass starts. An agent exit can start the next pass early.
    /// With --repo, events can bring just the next dispatch forward. Dispatches
    /// start at least 10 seconds apart, even with a smaller value.
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    every: u64,
    /// Signing key file used for token renewal before each pass.
    #[arg(long)]
    key: PathBuf,
    /// Lane table file, the one the standing loop runs with.
    #[arg(long)]
    lanes: PathBuf,
    /// TOML runner settings file, the one the standing loop runs with. cm run --help describes it.
    #[arg(long)]
    settings: PathBuf,
}

/// What a loop is for.
enum Work {
    /// The whole epoch, until stopped.
    Standing { refresh_from_brew: bool },
    /// The cards the owner named, in the owner's words.
    Motorcade {
        cards: Vec<Id>,
        word: String,
        repo: Option<String>,
    },
}

#[derive(clap::Args)]
pub(crate) struct MotorcadeArgs {
    /// A card the owner named. Its gates, bugs and children come with it. Repeat for more.
    #[arg(long, required = true, value_name = "CARD")]
    card: Vec<Id>,
    /// Hold competing starts only in this repository. Every named card must match
    /// at its registered pin. Omit for the whole epoch.
    #[arg(long, value_name = "OWNER/NAME", value_parser = motorcade_repo)]
    repo: Option<String>,
    /// What the owner said to call it. The log of this run, the log of the loop it holds and
    /// the refusal of a second motorcade quote it.
    #[arg(long, value_name = "WORDS", value_parser = words)]
    word: String,
    #[command(flatten)]
    inputs: LoopInputs,
}

fn motorcade_repo(name: &str) -> Result<String, &'static str> {
    if crate::adjudicate::why::repository_name(name) {
        Ok(name.to_owned())
    } else {
        Err("--repo needs owner/name")
    }
}

/// The owner's words on one line.
fn words(text: &str) -> Result<String, &'static str> {
    let words = stuck::one_line(text);
    if words.is_empty() {
        return Err("give what the owner said to call this motorcade. Only the owner calls one");
    }
    Ok(words)
}

pub(crate) async fn motorcade(ctx: &Ctx, args: MotorcadeArgs) -> Result<(), Error> {
    let MotorcadeArgs {
        card,
        word,
        repo,
        inputs,
    } = args;
    let work = Work::Motorcade {
        cards: card,
        word,
        repo,
    };
    repeating(ctx, inputs, work).await
}

async fn repeating(ctx: &Ctx, inputs: LoopInputs, work: Work) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    tracing::Span::current().record("epoch", epoch.as_str());
    // The loop carries the worker and release passes. Keep its future off the
    // command's stack, which also holds the tracing context in debug builds.
    Box::pin(repeat::run(ctx, epoch, inputs, work)).await
}

/// Where a motorcade sends traces when no `OTEL_*` endpoint is set, as [`traces`] says.
pub(crate) fn motorcade_traces(
    args: &MotorcadeArgs,
) -> Result<Option<telemetry::Configured>, Error> {
    repeat::telemetry(&args.inputs.settings)
}

/// Where the loop sends traces when no `OTEL_*` endpoint is set: its settings' `[telemetry]`.
pub(crate) fn traces(args: &RunArgs) -> Result<Option<telemetry::Configured>, Error> {
    // The first process of a loop that refreshes only picks the version that runs. That
    // one reads them, so settings this version refuses do not stop it from going back.
    if !args.loop_mode || args.refresh_from_brew && !repeat::handed_over() {
        return Ok(None);
    }
    match &args.settings {
        Some(settings) => repeat::telemetry(settings),
        None => repeat::telemetry(&Config::read()?.settings()?),
    }
}

/// For a command line this cm refuses: if it starts a loop that refreshes, and another version
/// last worked there, continues as that one. Otherwise returns, and the refusal stands.
pub(crate) fn go_back(
    refused: &clap::Error,
    epoch: impl FnOnce(Option<Id>) -> Result<Id, Error>,
) -> Result<(), Error> {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let given = |flag: &str| args.iter().any(|arg| arg == flag);
    let refreshes = given("run") && given("--loop") && given("--refresh-from-brew");
    if !refused.use_stderr() || !refreshes || given("--check") {
        return Ok(());
    }
    let mut rest = args.iter();
    let mut named = None;
    while let Some(arg) = rest.next() {
        let value = match arg.strip_prefix("--epoch") {
            Some("") => rest.next().map(String::as_str),
            Some(value) => value.strip_prefix('='),
            None => None,
        };
        if let Some(value) = value {
            named = Some(value.parse().map_err(Error::Input)?);
        }
    }
    repeat::go_back(&epoch(named)?, refused)
}

pub async fn run(ctx: &Ctx, args: RunArgs) -> Result<(), Error> {
    let epoch = ctx.epoch()?;
    if args.loop_mode {
        let key = args
            .key
            .ok_or_else(|| Error::Input("--loop requires --key".to_owned()))?;
        let inputs = LoopInputs {
            every: args.every.unwrap_or(EVERY),
            key,
            lanes: args.lanes.map_or_else(|| ctx.config()?.lanes(), Ok)?,
            settings: args.settings.map_or_else(|| ctx.config()?.settings(), Ok)?,
        };
        if args.check {
            return repeat::check_start(ctx, epoch, &inputs);
        }
        let refresh_from_brew = args.refresh_from_brew;
        return repeating(ctx, inputs, Work::Standing { refresh_from_brew }).await;
    }
    let landings = match &args.settings {
        Some(settings) => repeat::landings(settings)?,
        None => ship::Landings::default(),
    };
    pass(
        ctx,
        epoch,
        &mut None,
        Mode::Once {
            checkout: args.worktree.as_deref().or(args.checkout.as_deref()),
            landings: &landings,
            no_ship: args.no_ship,
            setups: setup::History::open(epoch)
                .inspect_err(|error| eprintln!("cm run: {error}"))
                .ok(),
        },
    )
    .await
}

enum Mode<'a> {
    Once {
        checkout: Option<&'a Path>,
        landings: &'a ship::Landings,
        no_ship: bool,
        setups: Option<setup::History>,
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

    fn refresh_setups(&mut self, events: &[types::Logged]) {
        match self {
            Self::Once { setups, .. } => {
                if let Some(setups) = setups {
                    setups.recover(events);
                    setups.refresh();
                }
            }
            Self::Loop(pass) => pass.refresh_setups(events),
        }
    }
}

#[derive(Clone, Copy)]
struct DemandTime {
    requested: SystemTime,
    received: u64,
}

impl DemandTime {
    fn stopped_before_claim(self, stopped: Option<(SystemTime, Stage)>) -> bool {
        matches!(stopped, Some((at, Stage::BeforeClaim)) if at <= self.requested)
    }
}

pub(crate) async fn start_read<T>(read: impl AsyncFn() -> Result<T, Error>) -> Result<T, Error> {
    let patience = api::patience().min(Duration::from_secs(40));
    api::within(Duration::from_secs(30)..patience, || Ok(read())).await
}

fn last_seq(events: &types::Events) -> u64 {
    events.entries.last().map_or(0, |event| event.seq)
}

async fn events_page(epoch: &Id, saved: Option<&types::Events>) -> Result<types::Events, Error> {
    let (after, lineage) = saved.map_or((None, None), |log| {
        (Some(last_seq(log)), Some(log.lineage.as_str()))
    });
    call!(
        with(epoch, "read")?,
        list_events,
        epoch.as_str(),
        after,
        lineage
    )
}

async fn read_events<'a>(
    epoch: &Id,
    saved: &'a mut Option<types::Events>,
) -> Result<&'a types::Events, Error> {
    let page = start_read(async || events_page(epoch, saved.as_ref()).await).await?;
    Ok(append_events(saved, page))
}

fn append_events(saved: &mut Option<types::Events>, page: types::Events) -> &types::Events {
    match (page.page, saved) {
        (types::PageWord::After, Some(log)) => {
            for entry in page.entries {
                if log.entries.last().is_none_or(|last| entry.seq > last.seq) {
                    log.entries.push(entry);
                }
            }
            log
        }
        (_, saved) => saved.insert(page),
    }
}

async fn pass(
    ctx: &Ctx,
    epoch: &Id,
    saved: &mut Option<types::Events>,
    mut mode: Mode<'_>,
) -> Result<(), Error> {
    let mut failed: Vec<&str> = Vec::new();
    let mut fail = |duty: &'static str, error: Error| {
        logging::diagnostic!("cm run: {duty}: {error}");
        failed.push(duty);
    };
    if let Mode::Loop(pass) = &mut mode
        && pass.turn == repeat::Turn::Maintenance
    {
        // A recent dispatch covered this boundary. Refresh the history for
        // cleanup and registration, keeping the cursor from before demand.
        let events = read_events(epoch, saved).await;
        pass.read(wait::Read::Events, &events);
        if let Ok(events) = &events {
            pass.scheduled_checks(epoch, events).await;
        }
        maintain(ctx, epoch, pass, events.ok(), fail).await;
        return Ok(());
    }
    let mut result = start_read(async || {
        let requested = SystemTime::now();
        let demand = call!(with(epoch, "run")?, get_demand, epoch.as_str())?;
        Ok((requested, demand))
    })
    .await;
    if let Mode::Loop(pass) = &mut mode {
        if let Ok(current) = &mut result {
            pass.refresh_pulls(epoch, current).await;
        }
        pass.read(wait::Read::Demand, &result);
        if let Ok((_, demand)) = &result {
            pass.still_claimable(&demand.lanes);
            tracing::debug!(lanes = demand.lanes.len(), "demand read");
            for row in &demand.lanes {
                tracing::debug!(
                    lane = row.lane,
                    capacity_left = row.capacity_left,
                    claimable = row.claimable.len(),
                    starts_pending = row.starts_pending,
                    starts_unclaimed = row.starts_unclaimed,
                    "lane demand"
                );
            }
        }
    }
    let (requested, demand) = match result {
        Ok((requested, demand)) => (requested, Some(demand)),
        Err(error) => {
            if matches!(mode, Mode::Once { .. }) {
                fail("demand", error);
            }
            (SystemTime::now(), None)
        }
    };
    let now = crate::tokens::now();
    let demand_time = DemandTime {
        requested,
        received: now,
    };
    if mode.interrupted().await {
        return Ok(());
    }
    // Read events after demand so card selection can see intervening claims.
    let events = match &demand {
        Some(_) => {
            let result = read_events(epoch, saved).await;
            if let Mode::Loop(pass) = &mut mode {
                pass.read(wait::Read::Events, &result);
                if let Ok(events) = &result {
                    tracing::debug!(count = events.entries.len(), "events read");
                }
            }
            result.map_err(|e| e.to_string())
        }
        None => Err("the demand could not be read".to_owned()),
    };
    // Confirmed launches can finish setup even when either API read fails.
    mode.refresh_setups(events.as_ref().map_or(&[], |e| e.entries.as_slice()));
    // Before the pass can return early, and before it reads which sessions stalled.
    if let Mode::Loop(pass) = &mode {
        pass.end_leftovers();
    }
    let sessions = match &mut mode {
        Mode::Loop(pass) if pass.duties() => pass.sessions(epoch).await,
        _ => None,
    };
    let unread = |why: &String| Error::Input(format!("the events could not be read: {why}"));
    let lanes = demand.as_ref().map_or(&[][..], |d| d.lanes.as_slice());
    let mut faulted = Vec::new();
    match (&mut mode, &demand, &events) {
        (Mode::Once { .. }, None, _) => {
            fail("faults", unread(&"the demand could not be read".to_owned()));
            fail("stalls", unread(&"the demand could not be read".to_owned()));
        }
        (Mode::Once { .. }, Some(_), Err(why)) => {
            starts(ctx, lanes, None, demand_time, |_| None)?;
            fail("demand", unread(why));
            fail("faults", unread(why));
            fail("stalls", unread(why));
        }
        (Mode::Once { setups, .. }, Some(_), Ok(events)) => {
            let events = &events.entries;
            starts(ctx, lanes, Some(events), demand_time, |id| {
                setups.as_ref()?.stopped(id)
            })?;
            detect_faults(lanes, events, now, &mut faulted, setups.as_ref());
            if let Err((_, error)) = file_faults(ctx, epoch, &mut faulted).await {
                fail("faults", error);
            }
            let in_flight = pending_cards(
                lanes,
                events,
                demand_time,
                setups.as_ref(),
                &history::Targets::default(),
            );
            let skip = |lane: &str, card: &str| {
                in_flight.contains(card) || waits_for_merge(lane, card, events)
            };
            if let Err((_, error)) = stalls(ctx, epoch, lanes, events, &faulted, now, skip).await {
                fail("stalls", error);
            }
        }
        (Mode::Loop(pass), _, Ok(events)) => {
            if let Err((span, error)) = pass.work(ctx, epoch, lanes, events, demand_time).await {
                span.in_scope(|| fail("stalls", error));
            }
        }
        (Mode::Loop(_), _, Err(_)) => {}
    }
    if mode.interrupted().await {
        return Ok(());
    }
    if let Mode::Loop(pass) = &mut mode {
        if !pass.duties() {
            return Ok(());
        }
        if let Some(sessions) = sessions {
            pass.adjudicate(ctx, epoch, sessions).await;
        }
        // After every start of the pass, which old clones must not hold up, and here because
        // `work` can return early.
        if let Ok(events) = &events
            && let Err(error) = pass.precept(epoch, events).await
        {
            tracing::info!("cm run: preceptor: {error}");
        }
        if pass.turn == repeat::Turn::Full {
            maintain(ctx, epoch, pass, events.ok(), fail).await;
        }
        return Ok(());
    }
    if let Err(error) = copy(ctx, epoch).await {
        fail("copy", error);
    }
    if let Mode::Once {
        checkout,
        landings,
        no_ship,
        ..
    } = mode
    {
        let out = once_status(ctx);
        let ship = lanes.iter().find(|l| same(&l.lane, SHIP));
        let room = ship.is_some_and(|l| l.capacity_left.unwrap_or(0) >= 1)
            && !faulted.iter().any(|fault| same(&fault.lane, SHIP));
        match (no_ship, checkout, &demand, ship) {
            (true, _, _, _) => {}
            (false, None, _, _) => out.line("no --worktree: the pass works no script lane"),
            (false, Some(_), None, _) => {
                fail("ship", unread(&"the demand could not be read".to_owned()))
            }
            (false, Some(dir), Some(_), Some(lane)) if !lane.claimable.is_empty() => {
                if !room {
                    out.line(format_args!("{SHIP}: no room on the lane"));
                } else if let Err(error) = shipped(ctx, epoch, dir, landings).await {
                    fail("ship", error);
                }
            }
            (false, Some(_), Some(_), _) => out.line(format_args!("{SHIP}: nothing claimable")),
        }
    }
    match failed.is_empty() {
        true => Ok(()),
        false => Err(Error::Input(format!(
            "the pass ran every duty it could, and these failed: {}",
            failed.join(", ")
        ))),
    }
}

async fn maintain(
    ctx: &Ctx,
    epoch: &Id,
    pass: &mut repeat::Pass<'_>,
    events: Option<&types::Events>,
    mut fail: impl FnMut(&'static str, Error),
) {
    if let Some(events) = events {
        pass.start_cleanup(epoch, events).await;
        if let Err(error) = pass.register(epoch, events).await {
            fail("register cards", error);
        }
    }
    if pass.interrupted().await {
        return;
    }
    if let Err(error) = copy(ctx, epoch).await {
        fail("copy", error);
    }
    let mut marked = 0;
    if let Err(error) = archive(epoch, pass, &mut marked).await {
        fail("archive", error);
    }
    if marked > 0 {
        tracing::info!("cm run: {marked} confirmed archived");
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

/// Only pre-claim exits known before demand can free a pending slot.
fn demand_pending(
    lane: &types::LaneDemand,
    events: &[types::Logged],
    demand: DemandTime,
    stopped: impl Fn(&str) -> Option<(SystemTime, Stage)>,
) -> usize {
    if lane.starts_pending == 0 {
        return 0;
    }
    let mut exited = 0;
    for start in started_on(events, &lane.lane) {
        if demand.received.saturating_sub(start.at) < CLAIM
            && let Some(launch) = start.launch.as_deref()
            && demand.stopped_before_claim(stopped(launch))
            && !events.iter().any(|event| matches!(
                &event.event, Some(types::EventView::ClaimEvent(claim)) if same(&claim.launch, launch)
            ))
        {
            exited += 1;
        }
    }
    (lane.starts_pending as usize).saturating_sub(exited)
}

fn pending_cards<'a>(
    lanes: &'a [types::LaneDemand],
    events: &[types::Logged],
    demand: DemandTime,
    setups: Option<&setup::History>,
    targets: &history::Targets,
) -> BTreeSet<&'a str> {
    let history = history::History::read(events);
    let mut in_flight = BTreeSet::new();
    for row in lanes {
        let count = history.pending(events, row, demand, setups);
        let found = history.candidates(
            row,
            (events, demand),
            count,
            targets,
            |_| false,
            |id| demand.stopped_before_claim(setups.and_then(|s| s.stopped(id))),
        );
        in_flight.extend(found.in_flight);
    }
    in_flight
}

// Without a forge read (a one-off count, a full lane or a board outage),
// ship's ask still explains the wait.
fn waits_for_merge(lane: &str, card: &str, events: &[types::Logged]) -> bool {
    same(lane, TRIAGE) && ship::hand_merge(events, card).is_some()
}

/// The one-off count charges every recent start, without reading gauges or leases.
fn wanted<'a>(
    lane: &'a types::LaneDemand,
    events: Option<&[types::Logged]>,
    demand: DemandTime,
    ceiling: usize,
    stopped: impl Fn(&str) -> Option<(SystemTime, Stage)>,
) -> Option<Vec<&'a str>> {
    lane.capacity_left.filter(|_| !same(&lane.lane, SHIP))?;
    let Some(events) = events else {
        return Some(Vec::new());
    };
    let hour = started_on(events, &lane.lane)
        .filter(|start| demand.received.saturating_sub(start.at) < HOUR)
        .count();
    // Only the events from the first recent start onward can contain its
    // claim or a later end to that claim.
    let recent = events.iter().position(|row| {
        row.verb == types::VerbWord::Start && demand.received.saturating_sub(row.at) < CLAIM
    });
    let recent = &events[recent.unwrap_or(events.len())..];
    let pending = demand_pending(lane, recent, demand, &stopped);
    let mut found = history::History::read(recent).candidates(
        lane,
        (recent, demand),
        pending,
        &history::Targets::default(),
        |card| !waits_for_merge(&lane.lane, card, events),
        |id| demand.stopped_before_claim(stopped(id)),
    );
    let slots = found.room.min(ceiling.saturating_sub(hour));
    found.cards.truncate(slots);
    Some(found.cards)
}

fn starts(
    ctx: &Ctx,
    lanes: &[types::LaneDemand],
    events: Option<&[types::Logged]>,
    demand: DemandTime,
    stopped: impl Fn(&str) -> Option<(SystemTime, Stage)>,
) -> Result<(), Error> {
    for lane in lanes {
        let Some(cards) = wanted(lane, events, demand, DEFAULT_CEILING, &stopped) else {
            continue;
        };
        let row = serde_json::json!({"lane": lane.lane, "start": cards.len(), "cards": cards});
        ctx.show(&row, || {
            format!(
                "{}: start {} for {}",
                lane.lane,
                cards.len(),
                cards.join(" ")
            )
        })?;
        if let Some(events) = events {
            for card in cards {
                if let Some(warning) = reviews::warning(card, events) {
                    eprintln!("{}", warning.line);
                }
            }
        }
    }
    Ok(())
}

// Keep the request's identifiers until the caller reports a failed duty.
type FilingResult<T = ()> = Result<T, (tracing::Span, Error)>;

/// One lane's or one card's call: a refusal about that one is printed and the duty goes on to
/// the next; one about the whole epoch fails the duty. Its answer, if it had one.
fn alone<T>(span: &tracing::Span, what: &str, sent: Result<T, Error>) -> FilingResult<Option<T>> {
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
            span.in_scope(|| logging::diagnostic!("cm run: {what}: refused {problem}"));
            Ok(None)
        }
        Err(error) => Err((span.clone(), error)),
    }
}

struct LaneFault {
    lane: String,
    reason: String,
    status: FaultStatus,
}

enum FaultStatus {
    Paused,
    Unfiled,
    Filed,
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

fn newly_filed_bug(written: &types::Written) -> Option<&str> {
    match &written.receipt {
        types::Receipt::Filed(receipt) if !written.repeated => Some(&receipt.bug),
        _ => None,
    }
}

/// Duty 3, from the events alone: after the lane's newest fault, the starts the loop recorded
/// on it, newest first. The loop starts a worker only for a card it saw, so one that claims
/// nothing has died. A worker that records its own start with a work token may just have found
/// the lane empty or full, so that start neither counts nor ends the walk, claimed or not. A
/// start whose launch made a claim ends the walk; one under ten minutes old neither counts
/// nor ends it. Three counted pause the lane with a fault, so the three the last fault
/// answered, and starts still inside their ten minutes, never file another. A start since
/// that fault whose claim's commit is not in its origin pauses the lane at once: the claim
/// was given back, and another start would fetch the same commit from the same origin.
fn detect_faults(
    lanes: &[types::LaneDemand],
    events: &[types::Logged],
    now: u64,
    faulted: &mut Vec<LaneFault>,
    setups: Option<&setup::History>,
) {
    let setup_failed = |launch: &str| setups.is_some_and(|s| s.failed(launch));
    let claimed: Vec<&str> = events
        .iter()
        .filter_map(|e| match &e.event {
            Some(types::EventView::ClaimEvent(claim)) => Some(claim.launch.as_str()),
            _ => None,
        })
        .collect();
    for lane in lanes.iter().filter(|l| l.capacity_left.is_some()) {
        let lane = &lane.lane;
        if faulted.iter().any(|fault| same(&fault.lane, lane)) {
            continue;
        }
        let after = &events[last_fault(events, lane).map_or(0, |(index, _)| index + 1)..];
        let started = || started_on(after, lane).filter(|e| e.actor == RUN);
        let absent = started()
            .rev()
            .find_map(|e| setups?.not_in_origin(e.launch.as_deref()?));
        if let Some((commit, origin)) = absent {
            faulted.push(LaneFault {
                status: FaultStatus::Unfiled,
                lane: lane.clone(),
                reason: format!(
                    "a claim on {lane} checks out {commit}, which {origin} does not hold, so its worktree cannot be set up"
                ),
            });
            continue;
        }
        let unclaimed = started()
            .rev()
            .take_while(|e| {
                let launch = e.launch.as_deref().unwrap_or_default();
                !claimed.iter().any(|c| same(c, launch))
            })
            .filter(|e| {
                now.saturating_sub(e.at) >= CLAIM && !e.launch.as_deref().is_some_and(setup_failed)
            })
            .count();
        if unclaimed < DEAD {
            continue;
        }
        faulted.push(LaneFault {
            status: FaultStatus::Unfiled,
            lane: lane.clone(),
            reason: format!("{DEAD} starts in a row on {lane} made no claim within ten minutes"),
        });
    }
}

async fn file_faults(ctx: &Ctx, epoch: &Id, faulted: &mut [LaneFault]) -> FilingResult {
    // Hold all lanes whose faults we found, even if a filing fails halfway through.
    for fault in faulted {
        if !matches!(fault.status, FaultStatus::Unfiled) {
            continue;
        }
        let lane = &fault.lane;
        let span = tracing::info_span!("fault", lane);
        let body = types::Reason {
            reason: fault.reason.clone(),
        };
        let sent = async {
            call!(
                with(epoch, "run")?,
                report_fault,
                epoch.as_str(),
                lane,
                &body
            )
        }
        .instrument(span.clone())
        .await;
        if let Some(written) = alone(&span, &format!("the fault on {lane}"), sent)? {
            fault.status = FaultStatus::Filed;
            if let Some(bug) = newly_filed_bug(&written) {
                tracing::info!(lane, bug, "fault filed");
            }
            ctx.answer(&written).map_err(|error| (span, error))?;
        }
    }
    Ok(())
}

/// Starts and changes of visibility leave work where it was, in both histories.
fn newest_work(events: &[types::Logged]) -> u64 {
    use types::VerbWord::{Archive, Start, Unarchive};
    events
        .iter()
        .filter(|e| !matches!(e.verb, Start | Archive | Unarchive))
        .map(|e| e.at)
        .max()
        .unwrap_or(0)
}

/// Duty 5: file at most one stall on `disputes` per lane, in claimable order. A card's day
/// starts at the latest of the epoch's newest write, its lease end and its met dates.
/// A card that was held is read, and a write in its history newer than the events counts
/// too. A claim and release after the last read cannot be seen: the stall's write carries no
/// age the service checks. It cannot see one stuck lane in an otherwise busy epoch. A person's
/// lane, a lane this pass faulted and cards covered by pending or confirmed starts are skipped.
async fn stalls<'a>(
    ctx: &Ctx,
    epoch: &Id,
    lanes: impl IntoIterator<Item = &'a types::LaneDemand>,
    events: &[types::Logged],
    faulted: &[LaneFault],
    now: u64,
    skip: impl Fn(&str, &str) -> bool,
) -> FilingResult {
    let newest = newest_work(events);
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
    let worked = lanes.into_iter().filter(|l| {
        l.capacity_left.is_some()
            && !faulted
                .iter()
                .any(|f| matches!(f.status, FaultStatus::Filed) && same(&f.lane, &l.lane))
    });
    for lane in worked {
        for card in &lane.claimable {
            if skip(&lane.lane, card) {
                continue;
            }
            let stall = tracing::info_span!("stall", lane = lane.lane, card);
            let mut since = newest;
            if held.iter().any(|h| same(h, card)) {
                let view = async { call!(with(epoch, "read")?, get_card, epoch.as_str(), card) }
                    .instrument(stall.clone())
                    .await;
                let Some(view) = alone(&stall, &format!("the card {card}"), view)? else {
                    continue;
                };
                since = since.max(newest_work(&view.history));
                if let types::StateView::ClaimView(claim) = &view.detail.standing {
                    since = since.max(claim.lease_until.unwrap_or(0));
                }
            }
            let Some(body) =
                stall_body(lane, card, since, now).map_err(|error| (stall.clone(), error))?
            else {
                continue;
            };
            let sent = async {
                call!(
                    with(epoch, "run")?,
                    report_stall,
                    epoch.as_str(),
                    &lane.lane,
                    &body
                )
            }
            .instrument(stall.clone())
            .await;
            if let Some(written) = alone(&stall, &format!("the stall of {card}"), sent)? {
                if let Some(bug) = newly_filed_bug(&written) {
                    tracing::info!(lane = lane.lane, card, bug, "stall filed");
                }
                ctx.answer(&written).map_err(|error| (stall, error))?;
                break;
            }
        }
    }
    Ok(())
}

fn stall_body(
    lane: &types::LaneDemand,
    card: &str,
    mut since: u64,
    now: u64,
) -> Result<Option<types::StallBody>, Error> {
    if let Some(outside) = &lane.outside
        && let Some((_, waits)) = outside.iter().find(|(name, _)| same(name, card))
    {
        for (after, met) in crate::adjudicate::dates(waits) {
            if !met {
                continue;
            }
            let at = OffsetDateTime::parse(after, &Rfc3339).map_err(|error| Error::BadReply {
                operation: "get_demand",
                why: format!("invalid date {after:?} for {card}: {error}"),
            })?;
            // Claims are checked on whole seconds. A fractional wait ends on the next one.
            let second = at.unix_timestamp() + i64::from(at.nanosecond() != 0);
            since = since.max(second.max(0) as u64);
        }
    }
    if now.saturating_sub(since) <= AGE {
        return Ok(None);
    }
    Ok(Some(types::StallBody {
        card: card.to_owned(),
        reason: format!(
            "{card} has sat claimable on {}, taken by nobody, since {}, past the age limit of a day",
            lane.lane,
            stamp(since)
        ),
    }))
}

/// Duty 6: the daily copy, when the newest is older than a day or there is none.
async fn copy(ctx: &Ctx, epoch: &Id) -> Result<(), Error> {
    let health = call!(api::client(None)?, get_health)?;
    if health.copy_age.is_some_and(|age| age <= COPY) {
        return Ok(());
    }
    ctx.answer(&call!(with(epoch, "run")?, write_copy)?)
}

/// Count a try before any fallible work so a failure also waits a day.
fn archive_cutoff(last_try: &mut Option<u64>, now: u64) -> Option<u64> {
    if last_try.is_some_and(|last| now.saturating_sub(last) < DAY) {
        return None;
    }
    *last_try = Some(now);
    Some(now.saturating_sub(ARCHIVE_AGE))
}

/// Duty 7: one cutoff for all batches. Count only replies the loop received.
async fn archive(epoch: &Id, pass: &mut repeat::Pass<'_>, marked: &mut usize) -> Result<(), Error> {
    let Some(cutoff) = pass.archive_cutoff() else {
        return Ok(());
    };
    let run = with(epoch, RUN)?;
    let body = types::ArchiveBody {
        cards: Vec::new(),
        ended_before: Some(cutoff),
        reason: "finished more than a week ago".into(),
    };
    while !pass.interrupted().await {
        let reply = call!(run, archive_cards, epoch.as_str(), &body)?;
        *marked += reply.cards.len();
        if reply.cards.is_empty() || reply.left.unwrap_or(0) == 0 {
            break;
        }
    }
    Ok(())
}

fn once_status(ctx: &Ctx) -> Out {
    if ctx.json { Out::Stderr } else { Out::Stdout }
}

/// Duty 4, the script lane: a start, a claim on the `ship` lane, the ship script, its report.
async fn shipped(
    ctx: &Ctx,
    epoch: &Id,
    dir: &Path,
    landings: &ship::Landings,
) -> Result<(), Error> {
    let launch = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
    // The start is sent with the claim's patience, under the one launch the claim carries.
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let start = telemetry::Reserved::new();
    start
        .scope(api::patiently(|| {
            let (run, epoch, body) = (with(epoch, "run")?, epoch.clone(), body.clone());
            Ok(async move { call!(run, record_start, epoch.as_str(), SHIP, &body) })
        }))
        .await?;
    claim_ship(
        ctx,
        epoch,
        ship::Source::Checkout(dir),
        launch,
        ShipStart::Once(Start::finished(&start)),
        landings,
    )
    .await
}

/// The loop has already recorded the start and reserved this card.
#[derive(clap::Args)]
pub(crate) struct ShipWorker {
    #[arg(long)]
    launch: Id,
    #[arg(long)]
    card: Id,
    #[arg(long, value_parser = |arg: &str| serde_json::from_str::<Origins>(arg))]
    origins: Origins,
    #[arg(long)]
    setup_status: PathBuf,
    /// The direct wait and queue summaries from [lanes.ship], in JSON.
    #[arg(long, value_parser = |arg: &str| serde_json::from_str::<ship::Landings>(arg))]
    landings: ship::Landings,
}

impl ShipWorker {
    pub(crate) async fn run(self, ctx: &Ctx) -> Result<(), Error> {
        if !std::env::var_os(RUN_WORKER_LAUNCH).is_some_and(|id| id == self.launch.as_str()) {
            return Err(Error::Input(
                "ship-worker requires a matching loop launch".into(),
            ));
        }
        let worker = claim_ship(
            ctx,
            ctx.epoch()?,
            ship::Source::Clone(&self.origins),
            self.launch,
            ShipStart::Loop {
                card: self.card,
                status: &self.setup_status,
            },
            &self.landings,
        );
        // A queue wait lasts a minute and API retries can last longer.
        // Keep polling the same worker until it finishes or is cancelled.
        tokio::pin!(worker);
        loop {
            if ship::cancelled(Some(&self.setup_status))? {
                return Ok(());
            }
            tokio::select! {
                biased;
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                result = &mut worker => return result,
            }
        }
    }
}

enum ShipStart<'a> {
    Once(Start),
    Loop { card: Id, status: &'a Path },
}

async fn claim_ship(
    ctx: &Ctx,
    epoch: &Id,
    source: ship::Source<'_>,
    launch: Id,
    start: ShipStart<'_>,
    landings: &ship::Landings,
) -> Result<(), Error> {
    let lane: Id = SHIP.parse().map_err(Error::Input)?;
    let body = types::ClaimBody {
        base: None,
        card: match &start {
            ShipStart::Once(_) => None,
            ShipStart::Loop { card, .. } => Some(card.to_string()),
        },
        launch: launch.to_string(),
    };
    let (start, status, out) = match start {
        ShipStart::Once(start) => (Some(start), None, once_status(ctx)),
        ShipStart::Loop { status, .. } => (Start::inherited(), Some(status), Out::Stdout),
    };
    let trace = telemetry::Claim::new(start);
    let reply = trace
        .scope(api::patiently(|| {
            let (ship, epoch, body) = (
                with(epoch, crate::tokens::Slot::Lane(SHIP))?,
                epoch.clone(),
                body.clone(),
            );
            Ok(async move { call!(ship, claim, epoch.as_str(), SHIP, &body) })
        }))
        .await;
    trace.answered(
        Launch {
            epoch: epoch.as_str(),
            id: Some(launch.as_str()),
            card: None,
            card_kind: None,
            lane: SHIP,
            account: None,
        },
        body.card.as_deref(),
        &reply,
    );
    let claimed = match reply {
        Ok(types::ClaimReply::Claimed(claimed)) => claimed,
        Ok(types::ClaimReply::Capped(capped)) => {
            out.line(format_args!(
                "{SHIP}: only cards at their attempt cap, filed {}",
                capped.bugs.join(" ")
            ));
            return Ok(());
        }
        Err(Error::Refused(types::Problem::Plain(p)))
            if p.code == types::ProblemPlainCode::NothingClaimable =>
        {
            out.line(format_args!("{SHIP}: nothing claimable"));
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    out.line(format_args!(
        "{SHIP}: claimed {} as launch {launch}",
        claimed.card
    ));
    let held = Held::Bare {
        epoch: epoch.clone(),
        lane,
        claim: claimed.claim.clone(),
        launch: Some(launch),
        card_kind: Some(claimed.card_kind),
    };
    let end = ship::run(epoch, &held, &claimed, source, status, landings)
        .await
        .unwrap_or_else(|error| End::Release(format!("the ship script failed: {error}")));
    let verdict = |verdict, findings, merge: Option<String>| {
        work::judged(&held, verdict, findings, merge, None, None).map(Report::result)
    };
    let finding = |word, text| {
        let finding = types::FindingBody {
            row: "new".to_owned(),
            text,
        };
        verdict(word, vec![finding], None)
    };
    // Only the script can establish a pass. Keep the observation through
    // all delivery retries, including a request whose receipt is delayed.
    let _delivery = match (&end, &claimed.judges) {
        (End::Passed, Some(types::RevisionBody::PullBody(pull))) => {
            blocked::Active::begin(status, &pull.head, blocked::Step::CheckVerdict)
        }
        (End::Accept(_), Some(types::RevisionBody::PullBody(pull))) => {
            blocked::Active::begin(status, &pull.head, blocked::Step::ShipVerdict)
        }
        _ => None,
    };
    let (report, stop) = match end {
        End::Cancelled => return Ok(()),
        End::Accept(merge) => (
            verdict(
                types::VerdictWord::Accept,
                Vec::new(),
                Some(merge.to_string()),
            )?,
            None,
        ),
        End::Passed => (verdict(types::VerdictWord::Accept, Vec::new(), None)?, None),
        End::Fix(why) => (finding(types::VerdictWord::Fix, why)?, None),
        End::Conflict(why) => (finding(types::VerdictWord::Conflict, why)?, None),
        End::Ask(why) => (Report::Ask { body: closing(why) }, None),
        End::WaitForPull(note) => (Report::wait(types::PullWord::Pull.into(), note, None), None),
        End::Waiting(why) => (Report::setup_release(why, None), None),
        End::SetupFailed(why) => (Report::setup_release(why.clone(), None), Some(why)),
        End::Release(why) => (Report::release(closing(why.clone())), Some(why)),
    };
    // Synchronous forge and Git commands can finish the script before the
    // timer gets another turn. Check again before any report.
    if ship::cancelled(status)? {
        return Ok(());
    }
    ctx.answer(&work::deliver_ship(&held, report, &claimed.card).await?)?;
    match stop {
        None => Ok(()),
        Some(why) => Err(Error::Input(format!("the claim was given back: {why}"))),
    }
}

fn closing(reason: String) -> types::Closing {
    types::Closing {
        reason,
        usage: None,
    }
}

/// A time in seconds since 1970, as the forge writes one, `2026-12-09T10:00:00Z`.
pub(crate) fn stamp(at: u64) -> String {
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
    use super::*;
    use std::time::{Duration, UNIX_EPOCH};

    #[tokio::test(start_paused = true)]
    async fn a_persistent_start_read_failure_stops_within_forty_seconds() {
        let began = tokio::time::Instant::now();
        let answer: Result<(), _> =
            start_read(async || Err(Error::Unavailable("offline".into()))).await;
        assert!(matches!(answer, Err(Error::Unavailable(why)) if why == "offline"));
        assert!(began.elapsed() < Duration::from_secs(40));
    }

    #[tokio::test(start_paused = true)]
    async fn a_start_read_survives_thirty_seconds_without_the_api() {
        let began = tokio::time::Instant::now();
        let answer = start_read(async || {
            if began.elapsed() < Duration::from_secs(30) {
                Err(Error::Unavailable("restarting".into()))
            } else {
                Ok("ready")
            }
        })
        .await;
        assert_eq!(answer.unwrap(), "ready");
        assert!(began.elapsed() < Duration::from_secs(40));
    }

    #[tokio::test(start_paused = true)]
    async fn delayed_503s_leave_a_start_read_after_thirty_seconds() {
        // At 1850ms even minimum jitter puts the fifth failure past 24s, too
        // late for a full 16s wait. At 39s the first reply crosses recovery.
        for latency in [Duration::from_millis(1850), Duration::from_secs(39)] {
            let began = tokio::time::Instant::now();
            let answer = start_read(async || {
                if began.elapsed() >= Duration::from_secs(30) {
                    return Ok("ready");
                }
                tokio::time::sleep(latency).await;
                Err(Error::Unavailable("restarting".into()))
            })
            .await;
            assert_eq!(answer.unwrap(), "ready");
            assert!(began.elapsed() < Duration::from_secs(40));
        }
    }

    #[test]
    fn archive_is_due_at_start_and_a_day_after_each_try() {
        let mut last = None;
        let now = 1_800_000_000;
        assert_eq!(archive_cutoff(&mut last, now), Some(now - 604_920));
        assert_eq!(archive_cutoff(&mut last, now + 23 * HOUR), None);
        assert!(archive_cutoff(&mut last, now + 24 * HOUR).is_some());
        assert_eq!(archive_cutoff(&mut last, now + 25 * HOUR), None);
    }

    #[test]
    fn only_a_failed_pre_claim_start_in_the_demand_snapshot_frees_a_pending_slot() {
        let demand = DemandTime {
            requested: UNIX_EPOCH + Duration::from_secs(1000),
            received: 1001,
        };
        let lane: types::LaneDemand = serde_json::from_value(serde_json::json!({
            "lane": "build", "claimable": ["card"], "capacity_left": 1,
            "starts_pending": 1, "starts_unclaimed": 0,
        }))
        .unwrap();
        let start = |seq, launch, at| {
            serde_json::from_value(serde_json::json!({
                "seq":seq, "at":at, "actor":"run", "verb":"start", "lane":"build", "launch":launch,
            }))
            .unwrap()
        };
        let claim: types::Logged = serde_json::from_value(serde_json::json!({
            "seq":3, "at":999, "actor":"work", "verb":"claim",
            "event":{"verb":"claim","lane":"build","launch":"failed"},
        }))
        .unwrap();
        let before = demand.requested - Duration::from_secs(1);
        let after = demand.requested + Duration::from_millis(100);
        for (at, outcome, stage, other_pending, claimed, expected) in [
            (401, before, Stage::BeforeClaim, true, false, 0), // Exactly 600 seconds: aged.
            (400, before, Stage::BeforeClaim, true, false, 0),
            (402, before, Stage::BeforeClaim, false, false, 1), // Still pending at 599 seconds.
            (401, before, Stage::AfterClaim, true, false, 0),
            (402, before, Stage::AfterClaim, true, false, 0),
            (1000, after, Stage::BeforeClaim, true, false, 0), // After demand was requested.
            (402, before, Stage::BeforeClaim, true, true, 0),
        ] {
            let mut events = vec![start(1, "failed", at)];
            if other_pending {
                events.push(start(2, "other", 970));
            }
            if claimed {
                events.push(claim.clone());
            }
            let failure = |id: &str| (id == "failed").then_some((outcome, stage));
            assert_eq!(
                wanted(&lane, Some(&events), demand, DEFAULT_CEILING, failure)
                    .unwrap()
                    .len(),
                expected,
                "{at}: other_pending={other_pending}, claimed={claimed}"
            );
        }
    }

    #[test]
    fn a_fractional_date_allows_a_full_day_from_the_next_second() {
        let lane = serde_json::from_value(serde_json::json!({
            "lane": "build", "claimable": ["ready"], "capacity_left": 1,
            "starts_pending": 0, "starts_unclaimed": 0,
            "outside": {"Ready": [
                {"after": "2026-12-09T09:59:59.001Z", "met": true},
                {"after": "2026-12-10T12:00:00Z", "met": false},
                {"live": "app", "met": true}
            ]}
        }))
        .unwrap();
        let rounded = 1_796_810_400;
        let body = |now| stall_body(&lane, "ready", rounded - DAY, now).unwrap();
        assert!(body(rounded + DAY).is_none());
        let stall = body(rounded + DAY + 1).unwrap();
        assert!(stall.reason.contains("since 2026-12-09T10:00:00Z,"));
    }

    #[test]
    fn a_bad_met_date_reports_the_card_instead_of_filing_a_stall() {
        let lane = serde_json::from_value(serde_json::json!({
            "lane": "build", "claimable": ["ready"], "capacity_left": 1,
            "starts_pending": 0, "starts_unclaimed": 0,
            "outside": {"ready": [{"after": "tomorrow", "met": true}]}
        }))
        .unwrap();
        assert!(matches!(
            stall_body(&lane, "ready", 0, DAY + 1),
            Err(Error::BadReply { operation: "get_demand", why })
                if why.contains("tomorrow") && why.contains("ready")
        ));
    }

    #[test]
    fn a_time_is_written_as_the_forge_writes_one() {
        assert_eq!(super::stamp(1_796_810_400), "2026-12-09T10:00:00Z");
        assert_eq!(super::stamp(951_782_400), "2000-02-29T00:00:00Z");
    }
}
