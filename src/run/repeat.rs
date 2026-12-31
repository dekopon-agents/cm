//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

mod adjudicate;
use adjudicate::preceptor;
mod admission;
pub(super) use admission::Provider;
use admission::{Decision, Permission, Stop};
mod check;
mod cleanup;
mod ended;
mod image;
mod interrupt;
mod migration;
mod named;
mod register;
mod step_over;
mod wake;
mod word;
pub(super) use wake::Turn;

pub(super) use interrupt::Interrupt;
use named::Scope;
pub(super) use named::{hold_pass, lock_file};

pub(crate) use adjudicate::AdjudicateWorker;
pub(crate) use check::CheckDraft;

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::future::{Either, join_all};
use futures_util::stream::{FuturesUnordered, StreamExt};
use serde::Deserialize;

use tracing::Instrument;

use super::gauge::{self, Account};
use super::history::{self, Budget, Targets};
use super::login::{Logins, Probe};
use super::release::{self, PrepareError};
use super::setup::{History, Lanes as SetupLanes, Starts, log_path};
use super::ship::Landings;
use super::wait::{Idle, Notices, Read};
use super::{
    DEFAULT_CEILING, DemandTime, LaneFault, Mode, RUN_WORKER_LAUNCH, SHIP, last_fault,
    refusal::{Refusals, Watch},
    reviews, stamp, start_read,
    traces::Traces,
};
use crate::Ctx;
use crate::api::{self, types};
use crate::card_files::CardFiles;
use crate::error::{DIRECT_GRANT, EngineMismatch, Error};
use crate::git::{self, References};
use crate::id::{Id, same};
use crate::lanes;
use crate::origins::Origins;
use crate::permissions::{self, Line, Unfilled};
use crate::plan::{call, with};
use crate::setup;
use crate::spawn::{self, Spec};
use crate::spend::{Counter, Kit, Price};
use crate::telemetry;
use crate::tokens;
use crate::work::{CloneOrigins, WorkerClone};
use crate::worktree::{Checkout, MERGE};

// Include interrupted and failed passes, but never the wait between them.
struct PassTimer(Instant);

impl Drop for PassTimer {
    fn drop(&mut self) {
        tracing::info!(duration_ms = self.0.elapsed().as_millis(), "pass ended");
    }
}

const MINIMUM: Duration = Duration::from_secs(10);

/// The time from one pass's start to the next, `--every` in seconds. Only a debug build, which
/// the tests run, reads `CM_TEST_EVERY_MS`, so a test need not sleep whole seconds.
fn interval(every: u64) -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CM_TEST_EVERY_MS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(every).max(MINIMUM)
}

/// Whether anything this loop started is still running. Between passes only, as it reaps.
fn workers() -> spawn::Workers {
    spawn::reap_detached().unwrap_or_else(|cause| {
        tracing::warn!("cm run: reaping agents: {cause}");
        spawn::Workers {
            running: true,
            ended: false,
        }
    })
}

pub(super) async fn run(
    ctx: &Ctx,
    epoch: &Id,
    inputs: super::LoopInputs,
    work: super::Work,
) -> Result<(), Error> {
    let mut cleanup = cleanup::Cleaner::default();
    // Keep ownership of the refresh folder through shutdown, even on a failed pass.
    let mut refresh = None;
    let result = passes(ctx, epoch, inputs, work, &mut cleanup, &mut refresh).await;
    cleanup.stop().await;
    result
}

async fn passes(
    ctx: &Ctx,
    epoch: &Id,
    inputs: super::LoopInputs,
    work: super::Work,
    cleanup: &mut cleanup::Cleaner,
    refresh: &mut Option<image::Refresh>,
) -> Result<(), Error> {
    let super::LoopInputs {
        every,
        key,
        lanes,
        settings,
    } = &inputs;
    let (every, key) = (*every, key.as_path());
    let files = CardFiles::beside(lanes)?;
    git::resets_push_urls(Path::new("."))?;
    let dir = setup::state_dir(epoch)?;
    let (mut scope, refreshes) = match work {
        super::Work::Standing { refresh_from_brew } => (Scope::Standing, refresh_from_brew),
        super::Work::Motorcade { cards, word, repo } => (
            Scope::motorcade(&dir, epoch, cards, &word, repo).await?,
            false,
        ),
    };
    let mut starting = true;
    let mut waiting = named::Waiting::default();
    let mut interrupt = Interrupt::listen()?;
    let started = image::start(&dir, epoch, &inputs, refreshes, &mut interrupt).await?;
    let Some((cm, refreshing)) = started else {
        if interrupt.draining() {
            scope.drained();
        }
        return Ok(());
    };
    *refresh = refreshing;
    let running = image::running()?;
    let every = interval(every);
    let minimum = every.min(MINIMUM);
    let mut setups = SetupLanes::default();
    let mut refusals = Refusals::open(&dir, settings)?;
    let mut traces = Traces::open(&dir, settings)?;
    #[cfg(target_os = "linux")]
    let _host = if matches!(scope, Scope::Standing) {
        telemetry::host::start(epoch, &dir)
    } else {
        None
    };
    let mut history = History::open(epoch)?;
    let mut events = None;
    let mut cursor = None;
    let mut checks = ShipChecks::default();
    let mut schedule = wake::Schedule::new(every, minimum);
    let status = super::Status::path(settings);
    let mut notices = Notices::new(epoch, &dir, &status)?;
    let mut idle = Idle::default();
    let mut stepped_over = step_over::SteppedOver::default();
    let mut targets = Targets::default();
    let mut registered = BTreeSet::new();
    let mut instructions = super::instructions::Notices::default();
    let mut outbox_unreadable = false;
    let mut releasers = BTreeMap::<String, release::Releaser>::new();
    let mut settled = release::Settled::default();
    let started = Instant::now();
    let mut word = word::Word::default();
    let mut pass = 0;
    while !interrupt.wait(Duration::ZERO).await {
        if interrupt.draining() {
            cleanup.stop().await;
        }
        let workers = workers();
        let draining = interrupt.draining();
        let began = Instant::now();
        let turn = schedule.begin(began, workers.ended, draining);
        let maintain = turn != Turn::Dispatch;
        if maintain {
            cleanup.next_pass();
            // Counts a held pass too: a release watches only from one pass to the next.
            pass += 1;
        }
        let tick = release::Tick {
            pass,
            every,
            running,
        };
        let pass_lock = if let Scope::Named(family) = &scope {
            family.pass_lock()
        } else {
            let Some(lock) = named::standing_pass(&dir)? else {
                // Only a pass can record how the work ended. A repository motorcade
                // can also collect this loop's deploy answers while it owns the passes.
                let unheard = releasers.values().any(release::Releaser::unheard);
                if interrupt.draining() && !workers.running && !unheard {
                    scope.drained();
                    break;
                }
                let scoped =
                    super::motorcade::Motorcade::read(epoch).is_some_and(|hold| hold.scoped());
                let left = waiting.look(&dir, epoch, || notices.waiting(&status, scoped))?;
                // A repository motorcade sends the current report itself.
                if !scoped {
                    word.say(epoch, None, &mut interrupt).await;
                }
                image::idle(&mut interrupt, schedule.until_pass().min(left)).await;
                continue;
            };
            if waiting.waited() {
                if let Err(error) = notices.resume_archive(&status) {
                    tracing::info!("cm run: cannot read the last archive try: {error}");
                }
            } else if starting {
                // A fresh standing loop sweeps on its first pass.
                notices.status.last_archive_try = None;
            }
            waiting = named::Waiting::default();
            Arc::new(lock)
        };
        // Nothing starts in a drain, so once all of it has ended, one more pass records how. A
        // deploy check still unanswered is a request of this process, not a child.
        let asking = releasers.values().any(release::Releaser::asking);
        let last = draining && !workers.running && !asking;
        let timer = PassTimer(began);
        let pass_time = SystemTime::now();
        // Refuse invalid release settings or old state before any work at boot. A bad
        // edit after startup must not stop token renewal or unrelated workers.
        let mut runner =
            read_settings(settings).map_err(|error| Error::Input(format!("settings: {error}")));
        let table = read_lanes(lanes).map_err(|error| Error::Input(format!("lanes: {error}")));
        let mut release_table = release::Table::default();
        let mut configured = false;
        if maintain && let Ok(runner) = &mut runner {
            configured = runner.release.is_some() || runner.release_each.is_some();
            release_table = runner.releases(table.as_ref().ok());
        }
        let no_release = maintain && runner.is_ok() && !configured;
        let mut unprepared = None;
        let releases = if scope.duties() && (starting || configured) {
            match release::prepare(&dir, &release_table) {
                Ok((settings, mut files)) => {
                    release::ran(&settings, &mut files, running);
                    Some((settings, files))
                }
                Err(PrepareError::Invalid(error)) if starting => return Err(error),
                Err(PrepareError::Invalid(error) | PrepareError::Journal(error)) => {
                    tracing::info!("cm run: release: {error}, trying again next pass");
                    unprepared = Some(error.to_string());
                    None
                }
            }
        } else {
            None
        };
        // An unreadable table still allows service renewal.
        let rows = table.as_ref().map_or(&[][..], |t| t.body.lanes.as_slice());
        if let Err(error) = renew(key, epoch, rows, &mut notices.status.remint) {
            if matches!(scope, Scope::Named(_)) {
                return Err(Error::Input(format!("cm run: renewal: {error}")));
            }
            tracing::info!("cm run: renewal: {error}");
        }
        if starting && let Scope::Named(family) = &scope {
            family.validate(epoch, &files).await?;
        }
        if maintain
            && let Ok(settings) = &runner
            && let Some(machine) = &settings.machine
        {
            instructions.refresh(machine, Some(lanes));
        }
        starting = false;
        tracing::info!("cm run: pass at {}", stamp(tokens::now()));
        if interrupt.wait(Duration::ZERO).await {
            break;
        }
        let config = table.and_then(|table| Config::read((lanes, table), settings, runner?));
        let signer = config.as_ref().ok().map(|c| crate::spend::Signer {
            epoch,
            key,
            adjudicate: c
                .runner
                .adjudicate
                .as_ref()
                .and_then(|table| table.kit(epoch))
                .is_some(),
            preceptor: c.runner.preceptor.is_some(),
        });
        let retry = crate::spend::retry(signer).await;
        // The limit's read below already announces an unreadable file and holds starts.
        if let Err(error) = &retry
            && !outbox_unreadable
            && !config
                .as_ref()
                .is_ok_and(|c| c.runner.run.spend_limit_usd.is_some())
        {
            tracing::info!("cm run: cannot retry spend: {error}");
        }
        outbox_unreadable = retry.is_err();
        if interrupt.wait(Duration::ZERO).await {
            break;
        }
        let mut spend = None;
        // A temporary settings error, or a new log directory, does not make
        // previously observed clone failures eligible for the watchdog.
        if let Ok(config) = &config {
            spend = notices
                .refresh_spend(config.runner.run.spend_limit_usd)
                .await;
            for row in config.table.body.lanes.iter().filter(|row| runs(row)) {
                let lane = row.head().name.as_str();
                if registered.contains(&lane.to_ascii_lowercase()) {
                    continue;
                }
                match history.register(lane, &config.folders.logs(lane)) {
                    Ok(()) => {
                        registered.insert(lane.to_ascii_lowercase());
                    }
                    Err(error) => tracing::info!(
                        lane,
                        "cm run: cannot register setup logs on {lane}: {error}"
                    ),
                }
            }
        }
        if let Scope::Named(family) = &mut scope {
            family.begin_pass();
        }
        refusals.begin_pass()?;
        for name in refusals.logins.missing() {
            if interrupt.halted().await {
                break;
            }
            let account = Account::parse(&name).map_err(|why| Error::Input(why.to_string()))?;
            refusals.logins.check(account);
        }
        let mut setup_holds = BTreeSet::new();
        let rows = releases
            .as_ref()
            .map_or(&[][..], |(rows, _)| rows.as_slice());
        let mut fact_rows = if unprepared.is_some() {
            release_table.valid_rows()
        } else {
            no_release.then(Vec::new)
        };
        let mut closed = config
            .as_ref()
            .ok()
            .filter(|_| scope.duties() && (releases.is_some() || fact_rows.is_some()))
            .map(|config| {
                config
                    .table
                    .body
                    .lanes
                    .iter()
                    .map(|lane| &lane.head().name)
                    .filter(|name| matches!(config.runner.ceiling(name), Ok(Hourly::Paused(_))))
                    .cloned()
                    .collect()
            });
        // A failed read leaves selection unknown. A hold still ends the turn.
        if !scope.duties() || draining || notices.spend_held() {
            notices.status.blocked_starts.clear();
        }
        if turn != Turn::Maintenance {
            checks.deferred.clear();
        }
        let mut pass = Pass {
            turn,
            checks: &mut checks,
            word: &mut word,
            running,
            rows: fact_rows.as_deref().unwrap_or(rows),
            closed: &mut closed,
            scope: &mut scope,
            config: config.as_ref(),
            notices: &mut notices,
            spend,
            idle: &mut idle,
            stepped_over: &mut stepped_over,
            account_holds: BTreeSet::new(),
            stopped: BTreeMap::new(),
            named_blocks: BTreeMap::new(),
            targets: &mut targets,
            interrupt: &mut interrupt,
            setups: &mut setups,
            history: &mut history,
            refusals: &mut refusals,
            setup_holds: &mut setup_holds,
            cleanup,
            pass_lock: &pass_lock,
            files: &files,
            began: pass_time,
            every,
            key,
            cm: &cm,
        };
        // Start the single tip query alongside demand. Join it even on a failed
        // pass, before running releases or reaping detached workers.
        let elapsed = began.duration_since(started);
        let table = (config.is_ok() && !draining).then_some(&release_table.rows);
        let ((), passed) = tokio::join!(
            async {
                if maintain {
                    settled.begin(rows, table, elapsed).await;
                }
            },
            telemetry::pass(pass.duties().then_some(epoch), async {
                if turn != Turn::Maintenance && pass.duties() && every > minimum && !draining {
                    cursor = wake::Cursor::before_demand(epoch, &mut events).await;
                    if pass.interrupted().await {
                        return Ok(());
                    }
                }
                super::pass(ctx, epoch, &mut events, Mode::Loop(pass)).await
            }),
        );
        passed?;
        if turn == Turn::Maintenance {
            if !checks.ready.is_empty() {
                schedule.request_dispatch();
            }
        } else {
            // A scheduled answer is good for just the following dispatch.
            checks.ready.clear();
        }
        traces.refresh();
        // Warn about expiring idle Claude logins too, after starts.
        if maintain
            && let Ok(config) = &config
            && config.uses_claude(epoch)
            && !interrupt.halted().await
        {
            let registered = config
                .accounts
                .get_or_init(|| admission::accounts(epoch))
                .await;
            notices.read(Read::Accounts, registered);
            for row in registered.iter().flat_map(|list| &list.accounts) {
                let Ok(account @ Account::Claude(_)) = Account::parse(&row.account) else {
                    continue;
                };
                if refusals.logins.due(account) {
                    if interrupt.halted().await {
                        break;
                    }
                    refusals.logins.check(account);
                }
            }
        }
        refusals.refresh()?;
        notices.sign_outs(refusals.logins.missing());
        notices.status.setup_holds = setups.model_holds();
        notices.publish(&status)?;
        setups.print_holds(&mut setup_holds);
        // After the pass's starts, so the release never delays a worker. The status is written
        // again after it, so what the pass found is told now and not a pass later.
        if maintain && scope.duties() && config.is_ok() {
            if let Some((mut settings, mut files)) = releases {
                let names: Vec<&str> = settings.iter().map(|s| s.name.as_str()).collect();
                notices.status.releases.keep(&names);
                if release_table.pins.is_empty() {
                    word.keep(&names);
                } else if !interrupt.halted().await {
                    let warnings = release_table.pins.inspect(&mut settings, None);
                    word.keep_with_pins(&settings, warnings, tokens::now());
                }
                let dir = Path::new(".");
                let mut reports = BTreeMap::new();
                let mut reads = release::Reads::new(&settings);
                while let Some(read) = reads.next(&files, &mut settled, dir, &mut interrupt).await {
                    // A signal during the read wins. Keep joining outstanding reads on stop.
                    if interrupt.wait(Duration::ZERO).await {
                        continue;
                    }
                    let release = read.release;
                    // The next loop begins it. What `cm watch` was told of it stands.
                    if interrupt.draining() && !files.in_flight(&release.name) {
                        continue;
                    }
                    let passed = releasers
                        .entry(release.name.clone())
                        .or_default()
                        .pass(&mut interrupt, epoch, read, dir, &mut files)
                        .instrument(tracing::info_span!("release", name = %release.name))
                        .await;
                    if let Some(head) = &passed.counted_zero {
                        settled.counted_zero(
                            &release.name,
                            head.clone(),
                            &mut release_table.rows,
                            elapsed,
                        );
                    }
                    reports.insert(release.name.clone(), passed);
                }
                if !interrupt.stopped() {
                    release::deploy(
                        tick,
                        &mut interrupt,
                        epoch,
                        &settings,
                        &mut files,
                        &mut releasers,
                        &mut reports,
                    )
                    .await;
                    // A partial release pass has no deploy observations. Keep the
                    // last complete report, including reviews and their clocks.
                    for (name, passed) in reports {
                        let now = tokens::now();
                        let stands = notices.status.releases.observe(&name, passed.row, now);
                        word.passed(&name, stands, passed.newest, passed.live, now);
                    }
                }
                fact_rows = Some(settings);
            } else if no_release {
                notices.status.releases.keep(&[]);
                word.keep(&[]);
            } else if let Some(why) = unprepared {
                let now = tokens::now();
                let named = release_table
                    .rows
                    .into_iter()
                    .filter(|(_, row)| row.is_table())
                    .map(|(name, _)| name)
                    .collect();
                let rows = notices.status.releases.unprepared(named, &why, now);
                word.unprepared(rows, now);
            }
            notices.publish(&status)?;
        }
        drop(timer);
        // The next owner must not overtake this report or open a competing facts pass.
        if maintain && scope.duties() && !interrupt.stopped() {
            word.say(epoch, checks.gates.take(), &mut interrupt).await;
            if let (Some(closed), Some(rows)) = (closed, fact_rows) {
                let fresh = word
                    .facts(epoch, &rows, running, closed, &mut interrupt)
                    .await;
                // A pull can become claimable without generating an event.
                if turn == Turn::Maintenance
                    && let Some((_, demand)) = fresh
                    && demand.lanes.iter().any(|row| {
                        !row.claimable.is_empty()
                            && row
                                .capacity_left
                                .is_some_and(|room| room > row.starts_pending)
                    })
                {
                    schedule.request_dispatch();
                }
            }
        }
        drop(pass_lock);
        if let Scope::Named(family) = &scope
            && matches!(family.progress, named::Progress::Finished)
        {
            // Release starts immediately. Keep the transport alive until its bounded
            // request has left the answer for whichever loop owns the next pass.
            cleanup.stop().await;
            drop(scope);
            while releasers.values().any(release::Releaser::asking) {
                if interrupt.wait(Duration::from_millis(100)).await {
                    break;
                }
            }
            break;
        }
        if last && !interrupt.stopped() {
            scope.drained();
            break;
        }
        if maintain
            && let Some(refresh) = refresh
            && refresh
                .between_passes(&mut interrupt, began, minimum, cleanup)
                .await
        {
            break;
        }
        if draining || !interrupt.draining() {
            schedule.idle(&mut interrupt, epoch, cursor.as_ref()).await;
        }
        if interrupt.draining() {
            cleanup.stop().await;
            if interrupt.wait(schedule.floor()).await {
                break;
            }
        }
    }
    Ok(())
}

/// Whether this process is a loop's own copy of cm.
pub(super) fn handed_over() -> bool {
    image::handed_over()
}

/// Continues as the version that last worked for `epoch`'s loop, if it is another one.
pub(super) fn go_back(epoch: &Id, refused: &clap::Error) -> Result<(), Error> {
    image::refused_arguments(&setup::state_dir(epoch)?, epoch, &refused.to_string())
}

/// `cm run --loop --check`: everything a start would refuse, and every lane it would hold but
/// those the settings pause.
pub(super) fn check_start(ctx: &Ctx, epoch: &Id, inputs: &super::LoopInputs) -> Result<(), Error> {
    let super::LoopInputs {
        key,
        lanes,
        settings,
        ..
    } = inputs;
    // The upgrade probe allows ten seconds for the whole command.
    let until = Instant::now() + Duration::from_secs(4);
    let mut expanded = None;
    let mut problems = Vec::new();
    if let Err(error) = tokens::read_key(key) {
        problems.push(format!("key: {error}"));
    }
    let table = read_lanes(lanes)
        .map_err(|error| problems.push(format!("lanes: {error}")))
        .ok();
    if let Err(error) = CardFiles::beside(lanes) {
        problems.push(error.to_string());
    }
    if let Err(error) = git::resets_push_urls(Path::new(".")) {
        problems.push(error.to_string());
    }
    match read_settings(settings) {
        Err(error) => problems.push(format!("settings: {error}")),
        Ok(mut runner) => {
            if let Err(error) = telemetry(settings) {
                problems.push(error.to_string());
            }
            let patterns = runner.release_each.is_some();
            let releases = runner.releases(table.as_ref());
            match release::prepare(&setup::state_dir(epoch)?, &releases) {
                Ok((rows, _)) if patterns => expanded = Some((rows, releases.pins)),
                Ok(_) => {}
                Err(PrepareError::Invalid(error) | PrepareError::Journal(error)) => {
                    problems.push(format!("release: {error}"));
                }
            }
            match table.map(|table| Config::read((lanes, table), settings, runner)) {
                Some(Ok(config)) => {
                    let held = config.held_lanes(epoch);
                    // A lane already says what is wrong with the file.
                    let unfit = config.unfit_harnesses().into_iter();
                    let unfit = unfit.filter(|why| !held.iter().any(|held| held.contains(why)));
                    problems.extend(unfit.collect::<Vec<_>>());
                    problems.extend(held);
                }
                Some(Err(error)) => problems.push(error.to_string()),
                None => {}
            }
        }
    }
    if !problems.is_empty() {
        return Err(Error::Input(problems.join(". ")));
    }
    let mut answer = serde_json::json!({"accepted": true});
    let mut lines =
        vec!["this cm can start the loop with these arguments, settings and lanes".to_owned()];
    if let Some((mut rows, pins)) = expanded {
        let warnings: Vec<_> = pins.inspect(&mut rows, Some(until)).into_values().collect();
        let names: Vec<_> = rows.iter().map(|r| r.name.as_str()).collect();
        lines.push(format!("release rows: {}", names.join(", ")));
        lines.extend(warnings.iter().map(|w| format!("warning: {w}")));
        answer["releases"] = serde_json::json!(names);
        answer["warnings"] = serde_json::json!(warnings);
    }
    ctx.show(&answer, || lines.join("\n"))
}

fn renew(
    key: &Path,
    epoch: &Id,
    rows: &[types::LaneRow],
    remint: &mut BTreeSet<String>,
) -> Result<(), Error> {
    let key = tokens::read_key(key)?;
    let result = tokens::renew(&key, epoch, rows, true, tokens::WINDOW)?;
    for warning in result.warnings.difference(remint) {
        tracing::warn!("cm run: {warning}");
    }
    *remint = result.warnings;
    Ok(())
}

pub(super) struct Pass<'a> {
    pub(super) turn: Turn,
    checks: &'a mut ShipChecks,
    word: &'a mut word::Word,
    running: release::Version,
    rows: &'a [release::Release],
    closed: &'a mut Option<Vec<String>>,
    scope: &'a mut Scope,
    config: Result<&'a Config, &'a Error>,
    notices: &'a mut Notices,
    spend: Option<(f64, Counter)>,
    idle: &'a mut Idle,
    stepped_over: &'a mut step_over::SteppedOver,
    account_holds: BTreeSet<String>,
    stopped: BTreeMap<Provider, Stop>,
    named_blocks: BTreeMap<String, String>,
    targets: &'a mut Targets,
    interrupt: &'a mut Interrupt,
    setups: &'a mut SetupLanes,
    history: &'a mut History,
    refusals: &'a mut Refusals,
    setup_holds: &'a mut BTreeSet<String>,
    cleanup: &'a mut cleanup::Cleaner,
    pass_lock: &'a Arc<crate::file_lock::FileLock>,
    files: &'a CardFiles,
    began: SystemTime,
    every: Duration,
    /// The signing key, for the tokens each adjudicator session is handed.
    key: &'a Path,
    /// This loop's own copy of cm, which every worker starts from.
    cm: &'a Path,
}

struct Config {
    /// The file `table` was read from.
    lanes: PathBuf,
    table: crate::lanes::Lanes,
    runner: Settings,
    /// Read with the table. Only a harness line that asks for it needs it to be right.
    permissions: Result<permissions::File, Error>,
    folders: Folders,
    landings: Landings,
    origins: Origins,
    accounts: tokio::sync::OnceCell<Result<types::QuotaAccounts, Error>>,
}

/// The loop's folders, beside its settings file.
#[derive(Clone)]
struct Folders(PathBuf);

impl Folders {
    fn beside(settings: &Path) -> Self {
        Self(settings.parent().unwrap_or(Path::new("")).to_owned())
    }

    // A lane is the same in any case, and on some disks a folder is not.
    fn worktrees(&self, lane: &str) -> PathBuf {
        self.0.join("trees.noindex").join(lane.to_ascii_lowercase())
    }

    fn logs(&self, lane: &str) -> PathBuf {
        self.0.join("logs").join(lane.to_ascii_lowercase())
    }

    fn reader_logs(&self, stage: &str) -> PathBuf {
        self.0.join(stage).join("logs")
    }

    fn reader_sessions(&self, stage: &str) -> PathBuf {
        self.0.join(stage).join("sessions")
    }
}

/// Whether the loop starts workers for this kind of lane.
fn runs(row: &types::LaneRow) -> bool {
    match row {
        types::LaneRow::ModelLane(_) => true,
        types::LaneRow::ScriptLane(row) => same(&row.lane.name, SHIP),
        types::LaneRow::PersonLane(_) => false,
    }
}

impl Logins {
    fn check(&mut self, account: Account<'_>) {
        match Login::read(account) {
            Ok(login) => self.observe(account, &Probe::ask(login.dir())),
            Err(error) => tracing::debug!(%account, %error, "cannot check login"),
        }
    }
}

impl Config {
    fn uses_claude(&self, epoch: &Id) -> bool {
        self.table.body.lanes.iter().any(|row| {
            matches!(self.runner.ceiling(&row.head().name), Ok(Hourly::Limit(_)))
                && row.engines().iter().any(|e| e.harness == "claude-print")
        }) || self
            .runner
            .adjudicate
            .as_ref()
            .and_then(|t| t.kit(epoch))
            .is_some_and(|(_, kit)| kit.harness == "claude-print")
            || self
                .runner
                .preceptor
                .as_ref()
                .is_some_and(|t| t.harness == "claude-print")
    }

    /// Why each lane the settings do not pause, and the adjudicators, could start nothing.
    fn held_lanes(&self, epoch: &Id) -> Vec<String> {
        let mut problems = Vec::new();
        for row in &self.table.body.lanes {
            let lane = row.head().name.as_str();
            let ceiling = self.runner.ceiling(lane);
            // A paused lane can be another loop's, whose harnesses and logins these are not.
            if let Ok(Hourly::Paused(_)) = ceiling {
                continue;
            }
            if let types::LaneRow::ModelLane(_) = row
                && let Err(error) = Model::lane(self, lane)
            {
                problems.push(format!("lane {lane}: {error}"));
            }
            // A ceiling of zero is a pause someone asked for.
            if self.runner.run.ceiling != 0
                && let Err(error) = ceiling
            {
                problems.push(format!("lane {lane}: {error}"));
            }
        }
        problems.extend(adjudicate::refused(self, epoch));
        if let Some(table) = &self.runner.preceptor
            && let Err(why) = table.duty(self)
        {
            problems.push(format!("preceptor: {why}"));
        }
        problems
    }

    /// Why an installed harness would not take the permissions its line asks for.
    fn unfit_harnesses(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (name, args) in &self.runner.harnesses {
            if !args.iter().any(|arg| arg == permissions::ARGUMENT) {
                continue;
            }
            match self
                .runner
                .command(name, "{model}", "{effort}", &self.permissions)
            {
                Ok(line) => problems
                    .extend((line.check().err()).map(|why| format!("harness {name}: {why}"))),
                Err(why) => problems.push(why.to_string()),
            }
        }
        problems
    }

    fn ship(&self) -> Result<Ship<'_>, Error> {
        let Some(types::LaneRow::ScriptLane(row)) = self.table.row(SHIP) else {
            return Err(Error::Input("no script row in the lane table".to_owned()));
        };
        Ok(Ship {
            origins: &self.origins,
            logs: self.folders.logs(SHIP),
            landings: &self.landings,
            capacity: row.limits.capacity as usize,
        })
    }

    fn read(
        (lanes, table): (&Path, crate::lanes::Lanes),
        settings: &Path,
        runner: Settings,
    ) -> Result<Self, Error> {
        let invalid = |error| Error::Input(format!("settings: {}: {error}", settings.display()));
        let origins = runner.origins().map_err(invalid)?;

        let landings = runner.landings().map_err(invalid)?;
        Ok(Self {
            lanes: lanes.to_owned(),
            permissions: permissions::File::above(lanes),
            table,
            folders: Folders::beside(settings),
            landings,
            runner,
            origins,
            accounts: Default::default(),
        })
    }
}

struct PlannedLane<'a> {
    row: &'a types::LaneDemand,
    /// Every card that may start. A model lane passes over some as it fills its free slots.
    cards: std::vec::IntoIter<&'a str>,
    room: usize,
    /// Other triage work, after the family has used its share of the hourly budget.
    later: Vec<&'a str>,
    unknown_target: bool,
    budget: Budget,
}

#[derive(Default)]
struct ShipChecks {
    /// Gates on the board for this scheduled report.
    gates: Option<Vec<String>>,
    // Early dispatch can select a hand merge, but only scheduled turns
    // consult the forge. A restored history cannot reuse a previous answer.
    deferred: BTreeSet<(String, String)>,
    ready: BTreeMap<(String, String), super::forge::Pull>,
}

enum Triage {
    Agent,
    Blocked(String),
    Refused(u64),
    Skip,
}

impl<'p> Pass<'p> {
    /// Only a pull wait moves the facts report ahead of starts. Its reply is
    /// fresh demand, so a merge or close can start ship on this very pass.
    pub(super) async fn refresh_pulls(
        &mut self,
        epoch: &Id,
        current: &mut (SystemTime, types::Demand),
    ) {
        if current
            .1
            .lanes
            .iter()
            .filter_map(|lane| lane.outside.as_ref())
            .flat_map(|cards| cards.values().flatten())
            .any(|wait| wait.pull.is_some())
            && let Some(closed) = self.closed.take()
            && let Some(fresh) = self
                .word
                .facts(epoch, self.rows, self.running, closed, self.interrupt)
                .await
        {
            *current = fresh;
        }
    }

    pub(super) fn archive_cutoff(&mut self) -> Option<u64> {
        super::archive_cutoff(&mut self.notices.status.last_archive_try, tokens::now())
    }

    pub(super) fn duties(&self) -> bool {
        self.scope.duties()
    }

    // Demand can rule a start out even if events or the board then fail.
    pub(super) fn still_claimable(&mut self, lanes: &[types::LaneDemand]) {
        self.notices.status.blocked_starts.retain(|start| {
            lanes.iter().any(|row| {
                same(&row.lane, &start.lane)
                    && row
                        .capacity_left
                        .is_some_and(|room| room > row.starts_pending)
                    && row.claimable.iter().any(|card| same(card, &start.card))
            })
        });
    }

    pub(super) fn read<T>(&mut self, read: Read, result: &Result<T, Error>) {
        self.notices.read(read, result);
    }

    pub(super) async fn interrupted(&mut self) -> bool {
        // Give the reactor a turn to deliver signals after synchronous Git and file
        // operations, even when the next API call would otherwise start immediately.
        self.interrupt.wait(Duration::ZERO).await
    }

    /// Whether nothing new may start: the loop is to stop now, or drains.
    async fn halted(&mut self) -> bool {
        self.interrupt.halted().await
    }

    pub(super) fn refresh_setups(&mut self, events: &[types::Logged]) {
        self.history.recover(events);
        self.refresh_outcomes();
    }

    fn refresh_outcomes(&mut self) {
        self.history.refresh();
        self.history.log_merges();
        self.setups.refresh(self.history, self.every);
        self.setups.print_holds(self.setup_holds);
        // Ship reports failures per launch, outside print_holds.
        if self.history.running_ships() > 0
            || !matches!(
                self.setups.starts(self.history, SHIP, self.began),
                Starts::Open
            )
        {
            self.setup_holds.insert(SHIP.to_owned());
        }
    }

    fn refresh_starts(&mut self, lane: &str) -> Starts {
        self.refresh_outcomes();
        self.setups.starts(self.history, lane, self.began)
    }

    async fn board(&mut self, epoch: &Id) -> Result<types::Board, Error> {
        let board =
            start_read(async || call!(with(epoch, "read")?, get_board, epoch.as_str(), None)).await;
        self.read(Read::Board, &board);
        if self.turn != Turn::Dispatch
            && let Ok(board) = &board
        {
            self.checks.gates = Some(word::ship_gates(&board.cards));
        }
        board
    }

    pub(super) async fn scheduled_checks(&mut self, epoch: &Id, events: &types::Events) {
        if self.interrupted().await {
            return;
        }
        let Ok(board) = self.board(epoch).await else {
            return;
        };
        for (lineage, bug) in std::mem::take(&mut self.checks.deferred) {
            if self.halted().await {
                return;
            }
            if lineage == events.lineage
                && let Ok((forge, _)) =
                    Self::merge_question(epoch, &bug, events, &board.cards).await
                && let Some(pull) = self.check_pull(&bug, &forge).await
                && pull.state != super::forge::State::Open
            {
                self.checks.ready.insert((lineage, bug), pull);
            }
        }
    }

    pub(super) async fn work(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &[types::LaneDemand],
        events: &types::Events,
        demand: DemandTime,
    ) -> super::FilingResult {
        if self.interrupted().await {
            return Ok(());
        }
        let history = history::History::read(&events.entries);
        self.targets.refresh(events, demand.received, |launch| {
            if history.claimed_card(launch).is_some() {
                return None;
            }
            self.history.target(launch)
        });
        self.stepped_over.refresh(lanes);
        self.history.stop_cancelled(&history);
        self.notices.status.ship_workers = self.history.live_ships(&history, &events.lineage);
        // Before a pass can return early. A named run does this too: it keeps the standing loop
        // from its passes.
        self.close_ended(epoch, &events.lineage, &history).await;
        if matches!(self.scope, Scope::Standing)
            && !lanes.iter().any(|lane| lane.capacity_left.is_some())
        {
            self.notices.demand(lanes);
            return Ok(());
        }
        let board = self.board(epoch).await;
        if self.interrupted().await {
            return Ok(());
        }
        let mut faulted = Vec::new();
        let in_flight = if let Ok(board) = board {
            // Rebuild from actual selections. Publication rejoins consecutive
            // failures to their first observation under the status lock.
            self.notices.status.blocked_starts.clear();
            self.notices.demand(lanes);
            faulted = board
                .lanes
                .into_iter()
                .filter(|row| row.paused)
                .map(|row| LaneFault {
                    status: super::FaultStatus::Paused,
                    reason: last_fault(&events.entries, &row.lane)
                        .map_or("lane is paused", |(_, reason)| reason)
                        .to_owned(),
                    lane: row.lane,
                })
                .collect();
            super::detect_faults(
                lanes,
                &events.entries,
                demand.received,
                &mut faulted,
                Some(self.history),
            );
            if self.duties() {
                self.idle(lanes, &board.cards, demand.received);
                if let Err((span, error)) = super::file_faults(ctx, epoch, &mut faulted).await {
                    span.in_scope(|| tracing::info!("cm run: faults: {error}"));
                }
            }
            if let Scope::Named(family) = self.scope {
                let read = family
                    .select(epoch, events, &board.cards, lanes, self.files)
                    .await;
                self.notices.read(Read::Ancestry, &read);
                // A drain ends the run, whatever still blocks its cards.
                if read.is_err() || self.interrupt.draining() {
                    return Ok(());
                }
                self.notices.read(Read::Configuration, &self.config);
                let Ok(config) = self.config else {
                    return Ok(());
                };
                self.named_blocks = family.blockers(&board.cards, lanes, &faulted, config);
                if family
                    .finished(epoch, &board.cards, &mut self.named_blocks, false)
                    .await
                {
                    family.progress = named::Progress::Finished;
                    return Ok(());
                }
            }
            if self.interrupt.draining() {
                return Ok(());
            }
            // A named run still needs to distinguish pending starts from work held by spend.
            if self.notices.spend_held()
                && (matches!(self.scope, Scope::Standing) || self.notices.spend_limit.is_none())
            {
                return Ok(());
            }
            let before = self.named_blocks.len();
            let in_flight = self
                .starts(
                    ctx,
                    epoch,
                    lanes,
                    (events, &board.cards, history),
                    demand,
                    &faulted,
                )
                .await;
            self.refresh_outcomes();
            if let Scope::Named(family) = self.scope {
                if self.named_blocks.len() > before
                    && !self.interrupt.draining()
                    && !in_flight.iter().any(|card| family.includes(card))
                    && family
                        .finished(epoch, &board.cards, &mut self.named_blocks, true)
                        .await
                {
                    family.progress = named::Progress::Finished;
                }
                if !self.duties() {
                    return Ok(());
                }
            }
            in_flight
        } else if !matches!(self.scope, Scope::Standing) {
            return Ok(());
        } else {
            // The board gates starts. Demand and events still suffice for stalls.
            let pending = super::pending_cards(
                lanes,
                &events.entries,
                demand,
                Some(self.history),
                self.targets,
            );
            self.notices.status.blocked_starts.retain(|start| {
                start.lineage == events.lineage
                    && start.generation == history.generation(&start.card)
                    && !pending.iter().any(|card| same(card, &start.card))
            });
            pending
        };
        if self.halted().await {
            return Ok(());
        }
        // A worker may have finished during the pass, even if the board failed.
        if self.spend_held() || self.halted().await {
            return Ok(());
        }
        // A retry can succeed after this pass has already held the lane.
        let lanes = lanes.iter().filter(|row| {
            !self.account_holds.contains(&row.lane)
                && !self.setup_holds.contains(&row.lane.to_ascii_lowercase())
        });
        super::stalls(
            ctx,
            epoch,
            lanes,
            &events.entries,
            &faulted,
            demand.received,
            |lane, card| {
                !self.scope.eligible(card, lane)
                    || in_flight.contains(card)
                    || (super::waits_for_merge(lane, card, &events.entries)
                        && !self.notices.closed(card))
            },
        )
        .await
    }

    /// Says each lane the loop starts workers for that has had nothing claimable, no start
    /// pending and no card working for `[run] idle_minutes`, once per idle stretch.
    fn idle(&mut self, lanes: &[types::LaneDemand], cards: &[types::CardLine], now: u64) {
        let Ok(config) = self.config else {
            return;
        };
        let working: BTreeSet<String> = cards
            .iter()
            .filter(|card| card.state == types::StateWord::Working)
            .map(|card| card.lane.to_ascii_lowercase())
            .collect();
        let read = lanes
            .iter()
            .filter(|row| {
                row.capacity_left.is_some()
                    && config.table.row(&row.lane).is_some_and(runs)
                    && !matches!(config.runner.ceiling(&row.lane), Ok(Hourly::Paused(_)))
            })
            .map(|row| {
                let busy = !row.claimable.is_empty()
                    || row.starts_pending > 0
                    || working.contains(&row.lane.to_ascii_lowercase());
                (row.lane.as_str(), busy)
            });
        let limit = config.runner.run.idle_minutes.saturating_mul(60);
        for (lane, seconds) in self.idle.observe(read, now, limit) {
            tracing::info!(
                lane,
                "cm run: idle: {lane} nothing claimable for {}m",
                seconds / 60
            );
        }
    }

    fn failed_start(
        &mut self,
        events: &types::Events,
        history: &history::History,
        lane: &str,
        card: &str,
        since: u64,
    ) {
        if self.duties() {
            self.notices
                .status
                .blocked_starts
                .push(super::blocked::Start {
                    lineage: events.lineage.clone(),
                    card: card.to_owned(),
                    lane: lane.to_owned(),
                    generation: history.generation(card),
                    since,
                });
        }
    }

    fn spend_held(&mut self) -> bool {
        if let Some((limit, counter)) = self.spend.take() {
            self.spend = self.notices.check_spend(limit, counter.update());
        }
        self.notices.spend_held()
    }

    fn block_named(&mut self, row: &types::LaneDemand, reason: String) {
        self.block_cards(&row.lane, row.claimable.iter().map(String::as_str), reason);
    }

    fn block_cards<'a>(
        &mut self,
        lane: &str,
        cards: impl Iterator<Item = &'a str>,
        reason: String,
    ) {
        let Scope::Named(family) = self.scope else {
            return;
        };
        for card in cards.filter(|card| family.on_lane(card, lane)) {
            self.named_blocks
                .entry(card.to_ascii_lowercase())
                .or_insert_with(|| reason.clone());
        }
    }

    fn account_hold(&mut self, lane: &str, card: &str, unknown_target: bool, stop: Stop) {
        self.account_holds.insert(lane.to_owned());
        let blocker = match stop {
            Stop::Held { detail, ceiling } => {
                let reason = ceiling.then(|| format!("held by {detail}"));
                self.notices.accounts_hold(lane, detail);
                reason
            }
            Stop::Missing(why) => Some(why),
            Stop::Unavailable => None,
        };
        if !unknown_target && let Some(reason) = blocker {
            self.block_cards(lane, std::iter::once(card), reason);
        }
    }

    async fn merge_question<'a>(
        epoch: &Id,
        bug: &str,
        events: &'a types::Events,
        board: &[types::CardLine],
    ) -> Result<(super::forge::Forge<'static>, &'a str), Triage> {
        let Some((gate, forge, cause)) = super::ship::hand_merge(&events.entries, bug) else {
            return Err(Triage::Agent);
        };
        // The board is newer than demand. A worker can already have taken
        // the bug, or asked a question of its own.
        let Some(row) = board.iter().find(|row| {
            same(&row.card, bug) && same(&row.lane, super::TRIAGE) && row.waits_on.is_empty()
        }) else {
            return Err(Triage::Skip);
        };
        if row.state != types::StateWord::Planned
            && !(row.state == types::StateWord::Working
                && history::claim_lapsed(epoch, &events.lineage, bug).await)
        {
            return Err(Triage::Skip);
        }
        // A ship gate can have a custom name. Use the actual dependency.
        if !board.iter().any(|row| {
            same(&row.card, gate)
                && same(&row.lane, SHIP)
                && row.waits_on.iter().any(|w| same(&w.card, bug))
        }) {
            return Err(Triage::Agent);
        }
        Ok((forge, cause))
    }

    async fn check_pull(
        &mut self,
        bug: &str,
        forge: &super::forge::Forge<'_>,
    ) -> Option<super::forge::Pull> {
        let read = forge.read_pull().await;
        self.notices
            .hand_merge(bug, forge, &read, !self.scope.priority(bug));
        read.ok()
    }

    async fn hand_merge(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lane: &str,
        bug: &str,
        (events, board): (&types::Events, &[types::CardLine]),
        budget: &mut Budget,
    ) -> Triage {
        let (forge, cause) = match Self::merge_question(epoch, bug, events, board).await {
            Ok(question) => question,
            Err(triage) => return triage,
        };
        let pull = if self.turn == Turn::Dispatch {
            let key = (events.lineage.clone(), bug.to_owned());
            // Admission can still refuse this start. Keep the question for
            // the next scheduled check until the board shows it resolved.
            let pull = self.checks.ready.remove(&key);
            self.checks.deferred.insert(key);
            let Some(pull) = pull else {
                return Triage::Skip;
            };
            pull
        } else {
            let Some(pull) = self.check_pull(bug, &forge).await else {
                return Triage::Skip;
            };
            pull
        };
        match pull.state {
            super::forge::State::Closed => return Triage::Agent,
            super::forge::State::Open => {
                return Triage::Blocked(format!(
                    "needs the maintainer to merge {}#{}",
                    forge.repo, forge.number
                ));
            }
            super::forge::State::Merged => {}
        }
        let merge = match pull.merge_oid() {
            Ok(merge) => merge,
            Err(why) => {
                tracing::info!(card = bug, "cm run: waiting for the merge commit: {why}");
                return Triage::Skip;
            }
        };
        // Finish a confirmed start even if a stop arrives during the claim.
        let opportunity = super::blocked::now();
        let mut reserved = false;
        let resume = async {
            let launch = Id::random().map_err(|e| Error::Input(format!("no randomness: {e}")))?;
            let start = tracing::info_span!("start", lane, card = bug, %launch);
            if budget.slots() > 0 {
                let run = with(epoch, "run")?;
                if self.halted().await || self.spend_held() {
                    return Ok(());
                }
                confirm_start(
                    epoch,
                    lane,
                    &launch,
                    |at| {
                        reserved = true;
                        budget.reserve(at);
                    },
                    run,
                    &start,
                )
                .await?;
                let reason = format!(
                    "Ship asked for a hand merge because {cause}. The maintainer merged {}#{} as {merge}. Ship can now check its tree.",
                    forge.repo, forge.number
                );
                crate::work::resume_merge(ctx, lane, bug, merge, reason, launch).await?;
            }
            Ok::<_, Error>(())
        };
        if let Err(error) = resume.await {
            tracing::info!(card = bug, "cm run: cannot resume ship: {error}");
            if !reserved && budget.slots() > 0 {
                return Triage::Refused(opportunity);
            }
        }
        Triage::Skip
    }

    async fn triage<'a>(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        plan: &mut PlannedLane<'a>,
        (events, board, history): (&types::Events, &[types::CardLine], &history::History),
        in_flight: &mut BTreeSet<&'a str>,
    ) {
        let lane = &plan.row.lane;
        let mut agents = Vec::new();
        for bug in plan.cards.by_ref() {
            if self.halted().await {
                break;
            }
            match self
                .hand_merge(ctx, epoch, lane, bug, (events, board), &mut plan.budget)
                .await
            {
                Triage::Agent => agents.push(bug),
                Triage::Blocked(reason) => self.block_cards(lane, std::iter::once(bug), reason),
                Triage::Refused(since) => {
                    self.failed_start(events, history, lane, bug, since);
                    in_flight.insert(bug);
                }
                Triage::Skip => {
                    in_flight.insert(bug);
                }
            }
        }
        plan.cards = agents.into_iter();
    }

    async fn starts<'a>(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &'a [types::LaneDemand],
        (events, board, mut history): (&types::Events, &[types::CardLine], history::History),
        demand: DemandTime,
        faulted: &[LaneFault],
    ) -> BTreeSet<&'a str> {
        let mut in_flight = BTreeSet::new();
        let mut planned = Vec::new();
        for row in lanes.iter().filter(|row| row.capacity_left.is_some()) {
            let lane = row.lane.as_str();
            if !row
                .claimable
                .iter()
                .any(|card| self.scope.eligible(card, lane))
            {
                continue;
            }
            if self.halted().await {
                return in_flight;
            }
            let pending = history.pending(&events.entries, row, demand, Some(self.history));
            let history::Candidates {
                mut cards,
                room,
                in_flight: reserved,
                unknown_target,
            } = history.candidates(
                row,
                (&events.entries, demand),
                pending,
                self.targets,
                |card| self.scope.eligible(card, lane),
                |id| demand.stopped_before_claim(self.history.stopped(id)),
            );
            in_flight.extend(reserved);
            // Reserve the entire lane in belt order before assigning its free slots.
            if let Scope::Named(_) = self.scope {
                cards.sort_by_key(|card| !self.scope.priority(card));
            }
            if pending >= row.claimable.len() && cards.is_empty() {
                tracing::debug!(lane, pending, "starts already pending");
                continue;
            }
            if let Some(fault) = faulted.iter().find(|f| same(&f.lane, lane)) {
                self.notices.fault(lane, &fault.reason);
                continue;
            }
            if same(lane, SHIP)
                && self
                    .history
                    .skip_ships(&history, &row.claimable, self.began)
            {
                self.setup_holds.insert(SHIP.to_owned());
                continue;
            }
            if matches!(
                self.setups.starts(self.history, lane, self.began),
                Starts::Hold
            ) {
                continue;
            }
            let config = match self.config {
                Ok(config) => config,
                Err(error) => {
                    self.notices.fault(lane, error);
                    continue;
                }
            };
            let limit = match config.runner.ceiling(lane) {
                Ok(Hourly::Limit(limit)) => limit,
                Ok(Hourly::Paused(why)) => {
                    self.notices.paused(lane, why);
                    continue;
                }
                Err(error) => {
                    self.notices.fault(lane, error);
                    continue;
                }
            };
            let ship = if same(lane, SHIP) {
                let ship = match config.ship() {
                    Ok(ship) => ship,
                    Err(error) => {
                        self.notices.fault(lane, error);
                        continue;
                    }
                };
                // Demand already discounts active leases. Independently bound
                // local workers by their log locks, including after a restart.
                let free = ship.capacity.saturating_sub(self.history.running_ships());
                cards.truncate(room.min(free));
                Some(ship)
            } else {
                None
            };
            if !cards.is_empty() {
                history
                    .resolve_leases(epoch, lane, events, demand.received)
                    .await;
                if same(lane, SHIP) {
                    // A lease can have ended without a lapse event.
                    self.notices.status.ship_workers.retain(|ship| {
                        if history.working(&ship.launch).is_some() {
                            return true;
                        }
                        ship.retire();
                        false
                    });
                }
            }
            let mut budget = history.budget(&events.entries, lane, demand, limit, self.history);
            if budget.slots() == 0 {
                if let Some((limit, release)) = budget.hold() {
                    self.notices.ceiling(lane, limit, release);
                }
                continue;
            }
            if let Some((amount, limit)) = self.notices.spend_limit {
                if !unknown_target && !cards.is_empty() {
                    self.block_named(
                        row,
                        format!("held by spend limit ${limit:.2} (spent ${amount:.2})"),
                    );
                }
                continue;
            }
            let mut later = Vec::new();
            if same(lane, super::TRIAGE) {
                // A hand merge spends a start immediately. Let every family agent
                // reach admission before considering the other repositories.
                let first = cards.partition_point(|bug| self.scope.priority(bug));
                if first > 0 {
                    later = cards.split_off(first);
                }
            }
            let mut plan = PlannedLane {
                row,
                cards: cards.into_iter(),
                room,
                later,
                unknown_target,
                budget,
            };
            if same(lane, super::TRIAGE) {
                self.triage(
                    ctx,
                    epoch,
                    &mut plan,
                    (events, board, &history),
                    &mut in_flight,
                )
                .await;
            }
            let ready = if let Some(ship) = ship {
                Ready::Ship(ship)
            } else {
                match Model::lane(config, lane) {
                    Ok(model) => Ready::Model(model),
                    Err(error) => {
                        self.notices.fault(lane, error);
                        continue;
                    }
                }
            };
            if plan.cards.len() == 0 {
                if row.capacity_left == Some(0) {
                    tracing::debug!(lane, "no room");
                } else {
                    tracing::debug!(lane, pending, "starts already pending");
                }
            }
            planned.push((plan, ready));
        }
        let Ok(config) = self.config else {
            return in_flight;
        };
        let mut landing =
            step_over::Landing::new(epoch, config, board, &events.entries, demand.received);
        // A round takes at most one card per lane. Only the API waits overlap.
        while !self.halted().await && !self.spend_held() {
            let mut reads = Vec::new();
            for (plan, ready) in &mut planned {
                if plan.room == 0 {
                    continue;
                }
                if plan.cards.len() == 0 && !plan.later.is_empty() && plan.budget.slots() > 0 {
                    plan.cards = std::mem::take(&mut plan.later).into_iter();
                    self.triage(ctx, epoch, plan, (events, board, &history), &mut in_flight)
                        .await;
                }
                let Some(card) = plan.cards.next() else {
                    continue;
                };
                let lane = plan.row.lane.as_str();
                if let Some((limit, release)) = plan.budget.hold() {
                    self.notices.ceiling(lane, limit, release);
                    plan.room = 0;
                    continue;
                }
                if matches!(self.refresh_starts(lane), Starts::Hold) {
                    plan.room = 0;
                    continue;
                }
                reads.push(async move {
                    let worker = match ready {
                        Ready::Model(model) => {
                            Worker::Model(model, model.select(epoch, lane, card).await?, ())
                        }
                        Ready::Ship(ship) => Worker::Ship(ship),
                    };
                    Some((plan, card, worker))
                });
            }
            if reads.is_empty() || self.halted().await {
                break;
            }
            let reads = join_all(reads).await;
            if self.halted().await {
                break;
            }
            let round: Vec<_> = reads
                .into_iter()
                .flatten()
                .filter(|(plan, card, _)| {
                    self.scope.priority(card)
                        || !same(&plan.row.lane, MERGE)
                        || !self.stepped_over.steps_over(card, &mut landing)
                })
                .collect();
            let providers = round.iter().filter_map(|(.., worker)| worker.provider());
            let local = self.observations(epoch, providers).await;
            if self.halted().await {
                break;
            }
            let replies =
                join_all(round.iter().map(|(.., worker)| async {
                    self.admit(epoch, worker.provider()?, &local).await
                }))
                .await;
            let mut sent = FuturesUnordered::new();
            for ((plan, card, worker), reply) in round.into_iter().zip(replies) {
                let lane = plan.row.lane.as_str();
                let worker = match worker {
                    Worker::Ship(ship) => Worker::Ship(ship),
                    Worker::Model(model, engine, ()) => match self.decision(engine.provider, reply)
                    {
                        Ok(grant) => Worker::Model(model, engine, grant),
                        Err(stop) => {
                            self.account_hold(lane, card, plan.unknown_target, stop);
                            continue;
                        }
                    },
                };
                plan.room -= 1;
                let opportunity = super::blocked::now();
                let account_name = worker.permission().map(Permission::account);
                let launch = match Id::random() {
                    Ok(launch) => launch,
                    Err(error) => {
                        tracing::info!(
                            lane,
                            card,
                            account = account_name.as_deref(),
                            "cm run: starts: {lane}: no launch randomness: {error}"
                        );
                        self.failed_start(events, &history, lane, card, opportunity);
                        plan.room = 0;
                        continue;
                    }
                };
                let trace = telemetry::Reserved::new();
                let start = tracing::info_span!("start", lane, card, %launch, account = account_name.as_deref());
                let run = match History::save_target(worker.logs(), &launch, card)
                    .and_then(|()| with(epoch, "run"))
                {
                    Ok(run) => run,
                    Err(error) => {
                        self.failed_start(events, &history, lane, card, opportunity);
                        start.in_scope(|| {
                            tracing::info!(
                                "cm run: starts: {lane} launch={launch} card={card}: {error}"
                            )
                        });
                        continue;
                    }
                };
                if self.halted().await || self.spend_held() {
                    break;
                }
                let setup = self.refresh_starts(lane);
                if matches!(setup, Starts::Hold) {
                    plan.room = 0;
                    continue;
                }
                if let Some(permission) = worker.permission()
                    && let Err(error) = permission.current(self.refusals)
                {
                    self.account_holds.insert(lane.to_owned());
                    tracing::info!(lane, card, "cm run: {error}");
                    plan.room = 0;
                    continue;
                }
                let pending = PendingStart {
                    plan,
                    card,
                    worker,
                    launch,
                    start,
                    trace,
                    opportunity,
                    setup,
                };
                sent.push(begin(pending.record(epoch, run)).await);
            }
            // Even a stop must drain every send, including retries of the same launch.
            while let Some((pending, reserved_at, confirmed)) = sent.next().await {
                let PendingStart {
                    plan,
                    card,
                    worker,
                    launch,
                    start,
                    trace,
                    opportunity,
                    setup,
                } = pending;
                let lane = plan.row.lane.as_str();
                if let Some(at) = reserved_at {
                    plan.budget.reserve(at);
                    self.targets.remember(&launch, lane, card, at);
                } else {
                    // A retry or a lost reply may already have reserved a seat.
                    self.failed_start(events, &history, lane, card, opportunity);
                }
                let _start = start.enter();
                let started = confirmed.and_then(|()| {
                    self.targets.confirm(&launch);
                    in_flight.insert(card);
                    self.history.confirm(lane, &launch, worker.logs(), card);
                    let _timing = telemetry::Start::finished(&trace).attach();
                    launch_worker(
                        ctx,
                        (epoch, self.cm),
                        (lane, card),
                        &worker,
                        (&launch, self.refusals),
                        (&events.entries, self.history),
                    )
                });
                match started {
                    Ok(()) => {
                        if let Some(permission) = worker.permission() {
                            self.started_on(permission);
                        }
                        self.notices.started(lane);
                        if matches!(setup, Starts::Retry) {
                            plan.room = 0;
                        }
                    }
                    Err(error) => {
                        tracing::info!(
                            "cm run: starts: {lane} launch={launch} card={card}: {error}"
                        );
                    }
                }
            }
        }
        // A lane without capacity made no request. A hold observed elsewhere
        // still explains its wait if it covers every one of its engines.
        for (plan, ready) in planned {
            if plan.row.capacity_left == Some(0)
                && let Ready::Model(model) = ready
                && model
                    .engines
                    .iter()
                    .all(|engine| self.stopped.contains_key(&engine.provider))
            {
                self.account_holds.insert(plan.row.lane.clone());
            }
        }
        in_flight
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    pub(super) machine: Option<Id>,
    #[serde(default)]
    run: RunSettings,
    #[serde(default)]
    pub(super) operator: BTreeMap<String, super::operator::Settings>,
    #[serde(default)]
    harnesses: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    prices: BTreeMap<String, Price>,
    #[serde(default)]
    lanes: BTreeMap<String, Lane>,
    push_through: Option<toml::Value>,
    gauge_override: Option<toml::Value>,
    reserve: Option<toml::Value>,
    adjudicate: Option<adjudicate::Table>,
    preceptor: Option<preceptor::Table>,
    /// Read by `cm clobber`, not by the loop: [`clobbers`].
    #[serde(default)]
    clobber: crate::clobber::Settings,
    /// Only the repositories that live somewhere other than the address their name makes.
    #[serde(default)]
    repositories: BTreeMap<String, toml::Value>,
    /// By name, a repository on this machine that repository's clones can borrow from.
    #[serde(default)]
    references: BTreeMap<String, toml::Value>,
    release: Option<release::Settings>,
    #[serde(rename = "release-each")]
    release_each: Option<toml::Value>,
    /// Read once, as the loop starts: [`telemetry`].
    telemetry: Option<crate::telemetry::Settings>,
    #[serde(skip)]
    malformed_ceilings: BTreeMap<String, Vec<String>>,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RunSettings {
    #[serde(deserialize_with = "read_ceiling")]
    ceiling: usize,
    spend_limit_usd: Option<f64>,
    /// Minutes a lane the loop starts workers for may sit with nothing claimable and
    /// nothing working before the loop says so.
    idle_minutes: u64,
    /// How many adjudicator starts on one yield may end without a move before the loop
    /// escalates it.
    adjudicate_tries: usize,
    profiles: Option<toml::Value>,
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            ceiling: DEFAULT_CEILING,
            spend_limit_usd: None,
            idle_minutes: DEFAULT_IDLE_MINUTES,
            adjudicate_tries: adjudicate::DEFAULT_TRIES,
            profiles: None,
        }
    }
}

const DEFAULT_IDLE_MINUTES: u64 = 60;

fn read_ceiling<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<usize, D::Error> {
    let value = toml::Value::deserialize(deserializer)?;
    let integer = value
        .as_integer()
        .ok_or_else(|| serde::de::Error::custom("run.ceiling must be a non-negative integer"))?;
    usize::try_from(integer).map_err(|error| {
        serde::de::Error::custom(format_args!(
            "run.ceiling must be a non-negative integer: {error}"
        ))
    })
}

/// Adds the retired `key` of `table` to the lines to change, if it is there.
fn note(lines: &mut Vec<String>, table: &str, key: &str, value: &Option<toml::Value>) {
    if value.is_some() {
        lines.push(format!("`{key}` under {table}"));
    }
}

impl Settings {
    fn releases(&mut self, lanes: Option<&lanes::Lanes>) -> release::Table {
        release::Table::expand(self.release.take(), self.release_each.take(), lanes)
    }

    fn kit(&self, harness: &str, model: &str, effort: &str) -> Kit {
        Kit {
            harness: harness.to_owned(),
            model: model.to_owned(),
            effort: effort.to_owned(),
            price: self.prices.get(model).copied(),
        }
    }

    fn engine_kit(&self, engine: &types::EngineRow) -> Kit {
        self.kit(&engine.harness, &engine.model, &engine.effort)
    }

    /// What to say when `model` has no `[prices]` row.
    fn unpriced(&self, model: &str) -> Option<String> {
        (!self.prices.contains_key(model)).then(|| format!("model {model} has no [prices] row"))
    }

    fn origins(&self) -> Result<Origins, Error> {
        let mut origins = Origins::default();
        let mut seen = BTreeMap::new();
        let mut problems = Vec::new();
        for (repository, origin) in &self.repositories {
            if let Some(first) = seen.insert(repository.to_ascii_lowercase(), repository) {
                problems.push(format!(
                    "repositories entry {repository:?} names the same repository as {first:?}"
                ));
            }
            match origin.as_str() {
                Some(origin) if has_inline_credentials(origin) => problems.push(format!(
                    "repositories entry {repository:?}: origin must not contain inline credentials"
                )),
                Some(origin) if absolute_or_remote(origin) => {
                    origins.except(repository, origin);
                }
                _ => problems.push(format!(
                    "repositories entry {repository:?}: origin must be an absolute path or a network address"
                )),
            }
        }
        let mut references = References::default();
        for (repository, path) in &self.references {
            match path.as_str().map(Path::new) {
                Some(path) if path.is_absolute() => {
                    references.insert(&origins.of(repository), path);
                }
                _ => problems.push(format!(
                    "references entry {repository:?}: must be an absolute path"
                )),
            }
        }
        if problems.is_empty() {
            origins.references = references;
            Ok(origins)
        } else {
            Err(Error::Input(problems.join(". ")))
        }
    }

    /// The keys an earlier cm read, each with its table, and what replaced them, in one message.
    /// Their values can hold a credential, so it shows none.
    fn retired(&self) -> Option<String> {
        let (mut origins, mut folders, mut profiles) = (Vec::new(), Vec::new(), Vec::new());
        for (name, lane) in &self.lanes {
            let table = format!("[lanes.{name}]");
            note(&mut origins, &table, "origin", &lane.origin);
            note(&mut origins, &table, "checkout", &lane.checkout);
            note(&mut folders, &table, "worktrees", &lane.worktrees);
            note(&mut folders, &table, "logs", &lane.logs);
            note(&mut profiles, &table, "profile", &lane.profile);
        }
        let mut duty = Vec::new();
        if let Some(table) = &self.adjudicate {
            table.retired(&mut duty, &mut profiles);
        }
        let said: Vec<_> = [
            (
                "cm clones a repository from the address its name makes, so a lane has no `origin` or `checkout`. Delete these lines",
                origins,
            ),
            (
                "cm keeps a lane's clones in trees.noindex/<lane> and its logs in logs/<lane>, beside the settings file. Delete these lines",
                folders,
            ),
            (
                "cm keeps adjudication logs in adjudicate/logs and its sessions in adjudicate/sessions, beside the settings file. Delete these lines",
                duty,
            ),
            (
                "The API orders Claude logins provider-wide. Delete these lines",
                profiles,
            ),
        ]
        .into_iter()
        .filter(|(_, lines)| !lines.is_empty())
        .map(|(why, lines)| format!("{why}: {}", lines.join(", ")))
        .collect();
        (!said.is_empty()).then(|| said.join(". "))
    }

    /// The keys an earlier cm read under a ship repository, which its own main now says, each
    /// with its table, in one sentence.
    fn retired_direct(&self) -> Option<String> {
        let mut lines = Vec::new();
        for (lane, settings) in &self.lanes {
            for (name, repository) in &settings.repositories {
                let keys = [
                    ("direct", &repository.direct),
                    ("workflows", &repository.workflows),
                ];
                lines.extend(
                    (keys.into_iter())
                        .filter(|(_, value)| value.is_some())
                        .map(|(key, _)| {
                            format!("`{key}` under [lanes.{lane}.repositories.{name:?}]")
                        }),
                );
            }
        }
        (!lines.is_empty()).then(|| {
            format!(
                "ship lands a repository directly when its main holds {DIRECT_GRANT}, which names the repository and the `workflows` to wait for, so the settings have no `direct` or `workflows`. Delete these lines: {}",
                lines.join(", ")
            )
        })
    }

    /// The direct wait and queue summaries from `[lanes.ship]`. Two entries
    /// naming one repository, and either key on another lane, are reported together.
    fn landings(&self) -> Result<Landings, Error> {
        let mut problems = Vec::new();
        for (lane, settings) in &self.lanes {
            if !same(lane, SHIP)
                && (!settings.repositories.is_empty() || settings.direct_wait_minutes.is_some())
            {
                problems.push(format!(
                    "lane {lane:?}: repositories and direct_wait_minutes belong under [lanes.ship]"
                ));
            }
        }
        let mut landings = Landings::default();
        if let Some(ship) = self.lane(SHIP) {
            if let Some(minutes) = ship.direct_wait_minutes {
                landings.wait_minutes = minutes;
            }
            let mut seen = BTreeMap::new();
            for (name, repository) in &ship.repositories {
                let key = name.to_ascii_lowercase();
                if let Some(first) = seen.insert(key.clone(), name) {
                    problems.push(format!(
                        "[lanes.ship.repositories] entry {name:?} names the same repository as {first:?}"
                    ));
                }
                if let Some(summary) = &repository.summary {
                    landings.summaries.insert(key, summary.clone());
                }
            }
        }
        if problems.is_empty() {
            Ok(landings)
        } else {
            Err(Error::Input(problems.join(". ")))
        }
    }

    fn lane(&self, lane: &str) -> Option<&Lane> {
        self.lanes
            .iter()
            .find_map(|(name, config)| same(name, lane).then_some(config))
    }

    fn harness(&self, name: &str) -> Option<&[String]> {
        self.harnesses
            .get(name)
            .filter(|args| args.first().is_some_and(|program| !program.is_empty()))
            .map(Vec::as_slice)
    }

    fn command(
        &self,
        harness: &str,
        model: &str,
        effort: &str,
        permissions: &Result<permissions::File, Error>,
    ) -> Result<Line, Unfilled> {
        let args = self.harness(harness).ok_or_else(|| Unfilled::NoCommand {
            harness: harness.to_owned(),
        })?;
        let args = args.iter().map(|arg| fill(arg, model, effort)).collect();
        Line::configured(harness, args, permissions)
    }

    fn ceiling(&self, lane: &str) -> Result<Hourly, Error> {
        let mut problems = self
            .malformed_ceilings
            .get(&lane.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        let given: Vec<_> = self
            .lanes
            .iter()
            .filter(|(name, _)| same(name, lane))
            .filter_map(|(name, config)| Some((name, config.ceiling.as_ref()?)))
            .collect();
        if problems.is_empty()
            && let [(name, toml::Value::Integer(0))] = given[..]
        {
            return Ok(Hourly::Paused(format!(
                "paused by the settings: ceiling = 0 under [lanes.{name}]"
            )));
        }
        let mut values = given.into_iter().map(|(_, value)| value);
        let mut limit = NonZeroUsize::new(self.run.ceiling)
            .ok_or_else(|| Error::Input("run.ceiling = 0 pauses starts".to_owned()))?;
        if let Some(value) = values.next() {
            match ceiling_value(value) {
                Ok(value) => limit = value,
                Err(error) => problems.push(error.to_string()),
            }
        }
        for value in values {
            problems.push("ceiling is specified again".to_owned());
            if let Err(error) = ceiling_value(value) {
                problems.push(error.to_string());
            }
        }
        if problems.is_empty() {
            Ok(Hourly::Limit(limit))
        } else {
            Err(Error::Input(problems.join(". ")))
        }
    }
}

/// How many starts that come to nothing a lane may have in an hour.
enum Hourly {
    Limit(NonZeroUsize),
    /// The settings give the lane a ceiling of 0. Holds what to say of it.
    Paused(String),
}

fn percentage(value: &toml::Value) -> Option<f64> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|used| used as f64))
        .filter(|used| (0.0..=100.0).contains(used))
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lane {
    /// Retired, and refused by [`Settings::retired`], as are the next four.
    checkout: Option<toml::Value>,
    origin: Option<toml::Value>,
    worktrees: Option<toml::Value>,
    logs: Option<toml::Value>,
    profile: Option<toml::Value>,
    profiles: Option<toml::Value>,
    ceiling: Option<toml::Value>,
    /// Queue summaries configured for ship.
    #[serde(default)]
    repositories: BTreeMap<String, ShipRepository>,
    /// Ship's: how long a direct landing waits for its runs.
    direct_wait_minutes: Option<u32>,
}

/// A repository's queue summary.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShipRepository {
    summary: Option<String>,
    /// Retired, and refused by [`Settings::retired_direct`].
    direct: Option<toml::Value>,
    /// Retired too.
    workflows: Option<toml::Value>,
}

/// Ship settings for a one-off pass.
pub(crate) fn landings(path: &Path) -> Result<Landings, Error> {
    read_settings(path)
        .map_err(|error| Error::Input(format!("settings: {error}")))?
        .landings()
        .map_err(|error| Error::Input(format!("settings: {}: {error}", path.display())))
}

/// `[clobber]` in the settings file `path`, and where it says each repository is.
pub(crate) fn clobbers(path: &Path) -> Result<(crate::clobber::Settings, Origins), Error> {
    let settings = read_settings(path)?;
    let origins = settings.origins()?;
    Ok((settings.clobber, origins))
}

pub(crate) fn read_lanes(path: &Path) -> Result<crate::lanes::Lanes, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    crate::lanes::parse(&text, &path.display().to_string())
}

fn ceiling_value(value: &toml::Value) -> Result<NonZeroUsize, Error> {
    match value {
        toml::Value::Integer(value) => usize::try_from(*value)
            .map_err(|error| Error::Input(format!("invalid ceiling {value}: {error}")))
            .and_then(|limit| {
                NonZeroUsize::new(limit)
                    .ok_or_else(|| Error::Input("ceiling must be positive".to_owned()))
            }),
        _ => Err(Error::Input(
            "ceiling must be a positive integer".to_owned(),
        )),
    }
}

pub(super) fn settings_detail(message: &str) -> String {
    if let Some(detail) = message.strip_prefix("invalid type: ") {
        // Serde's type errors can quote the unexpected value even without the source line.
        match detail.rsplit_once(", expected ") {
            Some((_, expected)) => format!("invalid type, expected {expected}"),
            None => "invalid type".to_owned(),
        }
    } else {
        message.to_owned()
    }
}

/// The settings' `[telemetry]`, read once as the loop starts. Settings that cannot be read leave
/// traces off, and each pass says why; a headers file that cannot be used stops the loop.
pub(super) fn telemetry(path: &Path) -> Result<Option<crate::telemetry::Configured>, Error> {
    let settings = match read_settings(path) {
        Ok(settings) => settings,
        Err(error) => {
            tracing::info!("cm run: traces from the settings are off: settings: {error}");
            return Ok(None);
        }
    };
    let base = path.parent().unwrap_or(Path::new(""));
    settings
        .telemetry
        .map(|telemetry| telemetry.load(base))
        .transpose()
        .map_err(|error| Error::Input(format!("settings: {}: {error}", path.display())))
}

pub(crate) fn prices(path: Option<&Path>) -> Result<BTreeMap<String, Price>, Error> {
    if let Some(path) = path {
        return Ok(read_settings(path)?.prices);
    }
    let path = crate::config::Config::read()?.settings()?;
    match read_settings(&path) {
        Ok(settings) => Ok(settings.prices),
        Err(Error::Io { why, .. }) if why.kind() == std::io::ErrorKind::NotFound => {
            Ok(BTreeMap::new())
        }
        Err(error) => Err(error),
    }
}

pub(super) fn read_settings(path: &Path) -> Result<Settings, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    let settings = parse_settings(text).map_err(|(text, error)| {
        // TOML's display includes the entire source line, which may contain an origin URL.
        let message = error.message();
        let detail = if message == "duplicate key"
            && let Some(key) = error.span().and_then(|span| text.get(span))
        {
            format!("{message} {key}")
        } else if message.starts_with("unknown field `ledger`") {
            "`ledger` is gone: cm reads the card files from the Git checkout the lane table is in. Delete this line"
                .to_owned()
        } else {
            settings_detail(message)
        };

        // Count characters up to the byte span, starting at 1:1 for a file-wide error.
        let start = error.span().map_or(0, |span| span.start);
        let mut lines = text[..text.floor_char_boundary(start)].split('\n');
        let column = lines.next_back().map_or(1, |tail| tail.chars().count() + 1);
        let line = lines.count() + 1;
        Error::Input(format!(
            "{}: line {line}, column {column}: {detail}",
            path.display()
        ))
    })?;
    let mut problems: Vec<_> = settings
        .prices
        .iter()
        .flat_map(|(name, p)| p.problems(name))
        .chain(settings.retired())
        .chain(settings.retired_direct())
        .collect();
    if settings
        .run
        .spend_limit_usd
        .is_some_and(|limit| !limit.is_finite() || limit < 0.)
    {
        problems.push("run.spend_limit_usd must be finite and non-negative".to_owned());
    }
    if settings.run.adjudicate_tries == 0 {
        problems.push("run.adjudicate_tries must be positive".to_owned());
    }
    problems.extend(settings.clobber.problems());
    let mut folders = BTreeMap::new();
    for (name, operator) in &settings.operator {
        operator.validate(name, &mut problems);
        for (dir, account) in operator.accounts() {
            if folders
                .insert(dir, account)
                .is_some_and(|earlier| earlier != account)
            {
                problems.push(
                    "use the same account for every operator profile sharing a config_dir".into(),
                );
            }
        }
    }
    problems.extend(settings.retired_quota());
    if !problems.is_empty() {
        return Err(Error::Input(format!(
            "{}: {}",
            path.display(),
            problems.join(", ")
        )));
    }
    Ok(settings)
}

fn parse_settings(mut text: String) -> Result<Settings, (String, toml::de::Error)> {
    let mut malformed = BTreeMap::<String, Vec<String>>::new();
    loop {
        match toml::from_str::<Settings>(&text) {
            Ok(mut settings) => {
                settings.malformed_ceilings = malformed;
                return Ok(settings);
            }
            Err(error) => {
                // Preserve normal TOML validation. Only a diagnostic on a ceiling
                // line in a named lane table can be recovered lane by lane.
                let Some((lane, range, line)) = error
                    .span()
                    .and_then(|span| ceiling_line(&text, span.start))
                else {
                    return Err((text, error));
                };
                malformed
                    .entry(lane.to_ascii_lowercase())
                    .or_default()
                    .push(format!("ceiling on line {line}: {}", error.message()));
                text.replace_range(range.clone(), &" ".repeat(range.len()));
            }
        }
    }
}

fn ceiling_line(text: &str, offset: usize) -> Option<(String, std::ops::Range<usize>, usize)> {
    let before = text.get(..offset)?;
    let start = before.rfind('\n').map_or(0, |at| at + 1);
    let end = text
        .get(offset..)?
        .find('\n')
        .map_or(text.len(), |at| offset + at);
    // An unclosed value can consume later lines before TOML pinpoints the error.
    // Look back for a ceiling line that itself fails to parse, such as "ceiling = [".
    let mut next = start;
    for line in text[..start].split_inclusive('\n').rev() {
        let line_end = next - 1;
        let line_start = next - line.len();
        next = line_start;
        if let Some(lane) = ceiling_lane(text, line_start, line_end)
            && toml::from_str::<toml::Table>(line).is_err()
        {
            return Some((
                lane,
                line_start..line_end,
                text[..line_start].lines().count() + 1,
            ));
        }
    }
    ceiling_lane(text, start, end).map(|lane| (lane, start..end, text[..start].lines().count() + 1))
}

fn ceiling_lane(text: &str, start: usize, end: usize) -> Option<String> {
    let line = text[start..end].trim_start();
    if !line.contains("ceiling") {
        return None;
    }
    let key = line.split_once('=').map_or(line, |(key, _)| key).trim_end();
    let header = text[..start]
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with('['))
        .unwrap_or_default();
    // Parse the key in its table's context, so quoted names and dotted keys
    // identify the same lane they would in valid TOML.
    // If a separator is missing or mistyped, also try the leading key on its own.
    std::iter::once(key)
        .chain(
            key.match_indices([' ', '\t', ':', '#'])
                .map(|(at, _)| &key[..at]),
        )
        .find_map(|key| {
            let key_document = format!("{header}\n{key} = 1");
            let table = toml::from_str::<toml::Table>(&key_document).ok()?;
            let (lane, fields) = table.get("lanes")?.as_table()?.iter().next()?;
            fields
                .as_table()?
                .contains_key("ceiling")
                .then(|| lane.clone())
        })
}

#[derive(Clone)]
struct Profile {
    name: String,
    path: PathBuf,
}

impl Profile {
    fn read(name: &str) -> Result<Self, Error> {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| Error::Input("HOME is needed to find the Claude profile".to_owned()))?;
        let path = PathBuf::from(home).join(format!(".claude-{name}"));
        let path = std::path::absolute(&path).map_err(|e| Error::io(&path, e))?;
        let dir = fs::metadata(&path).map_err(|e| Error::io(&path, e))?;
        if !dir.is_dir() {
            return Err(Error::Input(format!(
                "{} is not a directory",
                path.display()
            )));
        }
        Ok(Self {
            name: name.into(),
            path,
        })
    }
}

/// An account with what its worker needs to run on it.
#[derive(Clone)]
enum Login {
    Codex,
    Claude(Profile),
}

impl Login {
    fn read(account: Account<'_>) -> Result<Self, Error> {
        match account {
            Account::Codex => Ok(Self::Codex),
            Account::Claude(name) => Profile::read(name).map(Self::Claude),
        }
    }

    fn dir(&self) -> Option<&Path> {
        match self {
            Self::Codex => None,
            Self::Claude(profile) => Some(&profile.path),
        }
    }

    /// Runs the command on this account, whatever profile the runner's own environment names.
    fn give(&self, command: &mut Spec) {
        match self.dir() {
            Some(dir) => command.env("CLAUDE_CONFIG_DIR", dir),
            None => command.env_remove("CLAUDE_CONFIG_DIR"),
        };
    }
}

impl Login {
    fn account(&self) -> Account<'_> {
        match self {
            Self::Codex => Account::Codex,
            Self::Claude(profile) => Account::Claude(&profile.name),
        }
    }
}

pub(crate) async fn usage(ctx: &Ctx, name: &str, settings: Option<&Path>) -> Result<(), Error> {
    let account = Account::parse(name).map_err(|error| Error::Input(error.to_string()))?;
    settings.map(read_settings).transpose()?;
    let settings = settings.map_or_else(|| ctx.config()?.settings(), |p| Ok(p.to_owned()))?;
    let decision = admission::standalone(
        ctx.epoch()?,
        "admit".into(),
        account.provider(),
        Some(name),
        &settings,
        &mut Logins::default(),
    )
    .await?;
    let reason = match decision {
        Decision::Hold { detail, .. } => {
            let reason = detail.strip_prefix(&format!("{name} ")).unwrap_or(&detail);
            return Err(Error::UsageHeld {
                account: name.to_owned(),
                reason: reason.to_owned(),
            });
        }
        Decision::Start(permission) => {
            if let Some(why) = permission.standalone_hold()? {
                return Err(Error::UsageHeld {
                    account: name.to_owned(),
                    reason: format!("{why}. Retry for a new decision"),
                });
            }
            permission.reason
        }
    };
    ctx.show(
        &serde_json::json!({"account":name,"may_start":true,"reason":reason}),
        || format!("{account} may start ({reason})"),
    )
}

pub(crate) struct ReviewPlan {
    pub(crate) kit: Kit,
    pub(crate) command: Line,
    provider: Provider,
    pub(crate) origin: String,
}

impl ReviewPlan {
    pub(crate) async fn admit(
        &self,
        epoch: &Id,
        lane: &Id,
        settings: &Path,
    ) -> Result<Permission, Error> {
        admission::worker(
            epoch,
            lane,
            lane.into(),
            self.provider,
            None,
            settings,
            &mut Logins::default(),
        )
        .await
    }
}

/// Why no start on a script lane other than ship can work.
fn unrun_script(table: &crate::lanes::Lanes, lane: &str) -> Option<Error> {
    match table.row(lane)? {
        types::LaneRow::ScriptLane(_) if !same(lane, SHIP) => Some(Error::Input(format!(
            "a script judges this lane, and the loop runs only the script lane {SHIP}: name {SHIP} as the lane of its gates"
        ))),
        _ => None,
    }
}

fn model_row<'a>(
    table: &'a crate::lanes::Lanes,
    lane: &str,
) -> Option<&'a types::LaneRowModelLane> {
    match table.row(lane)? {
        types::LaneRow::ModelLane(row) => Some(row),
        _ => None,
    }
}

/// Resolve the same model and usage authorization as the runner, without needing
/// worker directories.
pub(crate) fn review_plan(
    lane: &Id,
    repo: &str,
    lanes: &Path,
    settings: &Path,
) -> Result<ReviewPlan, Error> {
    let table = read_lanes(lanes)?;
    let row =
        model_row(&table, lane.as_str()).ok_or_else(|| Error::UnknownWorkerLane(lane.clone()))?;
    let runner = read_settings(settings)?;
    let kit = &row.kit;
    let permissions = permissions::File::above(lanes);
    let command = runner.command(&kit.harness, &kit.model, &kit.effort, &permissions);
    let provider = Provider::of(&kit.harness);
    let origins = runner.origins();
    match (command, provider, origins) {
        (Ok(command), Ok(provider), Ok(origins)) => Ok(ReviewPlan {
            kit: runner.kit(&kit.harness, &kit.model, &kit.effort),
            command,
            provider,
            origin: origins.of(repo),
        }),
        (command, provider, origins) => Err(Error::WorkerSettings {
            lane: lane.clone(),
            problems: [
                command.err().map(|e| e.to_string()),
                provider.err(),
                origins.err().map(|e| e.to_string()),
            ]
            .into_iter()
            .flatten()
            .collect(),
        }),
    }
}

pub(crate) struct WorkerPlan {
    pub(crate) dir: PathBuf,
    pub(crate) clone: Option<WorkerClone>,
    pub(crate) command: Line,
    pub(crate) kit: Option<Kit>,
    /// The kit is one of its lane's `also` engines, not the lane's first.
    pub(crate) also: bool,
    pub(crate) adopts: bool,
    start: ManualStart,
}

enum ManualStart {
    Unmetered,
    Metered {
        provider: Provider,
        only: Option<Login>,
        settings: PathBuf,
        picked: OnceCell<Box<Permission>>,
    },
}

fn command_profile() -> Result<Profile, Error> {
    let invalid =
        || Error::Input("claude requires CLAUDE_CONFIG_DIR to name ~/.claude-<profile>".to_owned());
    let dir = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .ok_or_else(invalid)?;
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| Error::Input("HOME is needed to find the Claude profile".to_owned()))?;
    if !dir.is_absolute() || dir.parent() != Some(home.as_path()) {
        return Err(invalid());
    }
    let name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix(".claude-"))
        .ok_or_else(invalid)?;
    Account::claude(name).map_err(|error| Error::Input(format!("CLAUDE_CONFIG_DIR: {error}")))?;
    Profile::read(name).map_err(|error| Error::Input(format!("CLAUDE_CONFIG_DIR: {error}")))
}

impl WorkerPlan {
    pub(crate) fn explicit(dir: PathBuf, command: Line) -> Self {
        Self {
            dir,
            clone: None,
            command,
            kit: None,
            also: false,
            adopts: false,
            start: ManualStart::Unmetered,
        }
    }

    /// Why this plan's worker may not run a claim that says to start on `engine`, if it may
    /// not. The API leaves `engine` out for a card that names no model, which runs on the
    /// lane's first. A command given by hand has no kit, and runs whatever the claim says.
    pub(crate) fn other_engine(&self, engine: Option<&types::EngineRow>) -> Option<EngineMismatch> {
        let kit = self.kit.as_ref()?;
        let same = match engine {
            None => !self.also,
            Some(engine) => {
                engine.harness == kit.harness
                    && engine.model == kit.model
                    && engine.effort == kit.effort
            }
        };
        (!same).then(|| EngineMismatch {
            claimed: engine.cloned(),
            started: types::EngineRow {
                harness: kit.harness.clone(),
                model: kit.model.clone(),
                effort: kit.effort.clone(),
            },
        })
    }

    pub(crate) fn meter_supplied_command(&mut self, settings: Option<&Path>) -> Result<(), Error> {
        let program = self
            .command
            .args
            .first()
            .and_then(|arg| Path::new(arg).file_name());
        // On case-insensitive volumes, these spellings run the same executable.
        let login = match program.and_then(|name| name.to_str()) {
            Some(name) if name.eq_ignore_ascii_case("codex") => Ok(Login::Codex),
            Some(name) if name.eq_ignore_ascii_case("claude") => {
                command_profile().map(Login::Claude)
            }
            _ => return Ok(()),
        };
        let login = match (login, settings.map(read_settings).transpose()) {
            (Ok(login), Ok(_)) => login,
            (Err(profile), Err(settings)) => {
                return Err(Error::Input(format!("{profile}. {settings}")));
            }
            (Err(error), _) | (_, Err(error)) => return Err(error),
        };
        self.start = ManualStart::Metered {
            provider: login.account().provider(),
            only: Some(login),
            settings: settings.map_or_else(
                || crate::config::Config::read()?.settings(),
                |p| Ok(p.to_owned()),
            )?,
            picked: OnceCell::new(),
        };
        Ok(())
    }

    /// The chosen account, or the caller's explicit login before admission.
    fn login(&self) -> Option<&Login> {
        match &self.start {
            ManualStart::Metered { only, picked, .. } => {
                picked.get().map(|choice| &choice.login).or(only.as_ref())
            }
            ManualStart::Unmetered => None,
        }
    }

    pub(crate) fn configured_account(&self) -> Option<String> {
        self.login().map(|login| login.account().to_string())
    }

    pub(crate) fn profile_dir(&self) -> Option<&Path> {
        self.login().and_then(Login::dir)
    }

    pub(crate) async fn start_gate(
        &self,
        epoch: &Id,
        lane: &Id,
        history: &mut Logins,
    ) -> Result<Option<&Permission>, Error> {
        let ManualStart::Metered {
            provider,
            only,
            settings,
            picked,
        } = &self.start
        else {
            return Ok(None);
        };
        let name = only.as_ref().map(|l| l.account().to_string());
        let permission = admission::worker(
            epoch,
            lane,
            lane.into(),
            *provider,
            name.as_deref(),
            settings,
            history,
        )
        .await?;
        Ok(Some(picked.get_or_init(|| Box::new(permission))))
    }

    pub(crate) fn switch(&self) -> Option<&str> {
        let ManualStart::Metered { picked, .. } = &self.start else {
            return None;
        };
        picked.get()?.switch.as_deref()
    }

    pub(crate) fn started(&self, history: &mut Logins) {
        if let Some(login) = self.login() {
            history.started(login.account());
        }
    }
}

/// Resolve only the defaults used by a manual worker, on the lane's engine at `engine`. Its
/// output stays on the terminal.
pub(crate) fn manual(
    (lane, engine): (&Id, usize),
    launch: &Id,
    (lanes, table): (&Path, &crate::lanes::Lanes),
    settings: Option<&Path>,
    checkout: Checkout,
    command: Vec<String>,
) -> Result<WorkerPlan, Error> {
    let row = table
        .row(lane.as_str())
        .ok_or_else(|| Error::UnknownWorkerLane(lane.clone()))?;
    let rows = row.engines();
    let configured = command.is_empty();
    if configured && engine >= rows.len() {
        return Err(Error::WorkerWithoutKit(lane.clone()));
    }
    let runner = settings.map(read_settings).transpose()?;
    let checkout = match (checkout, settings) {
        (Checkout::Default, Some(settings)) => {
            let root = Folders::beside(settings).worktrees(&row.head().name);
            Checkout::find(Some(root.join(launch.as_str())))?
        }
        (checkout, _) => checkout,
    };
    let origins = match &runner {
        Some(settings) if checkout.needs_origin()? => settings.origins().map(Some),
        _ => Ok(None),
    };
    let (dir, missing) = match checkout {
        Checkout::Existing(dir) => (Ok(dir), false),
        Checkout::Missing(dir) => (Ok(dir), true),
        Checkout::Default => (
            Err("no settings file to put its worktree beside. Give --worktree"),
            true,
        ),
    };
    // Any engine that can't start is the lane's fault, whichever one this worker runs on.
    let chosen = match configured {
        true => {
            let permissions = permissions::File::above(lanes);
            engines(runner.as_ref(), &rows, &permissions)
                .map(|engines| engines.into_iter().nth(engine))
        }
        false => Ok(None),
    };
    match (dir, origins, chosen) {
        (Ok(dir), Ok(origins), Ok(chosen)) => {
            let (command, kit, also, start) = match chosen {
                Some(engine) => (
                    engine.command,
                    Some(engine.kit),
                    engine.also,
                    ManualStart::Metered {
                        provider: engine.provider,
                        only: None,
                        settings: settings
                            .ok_or_else(|| Error::Input("model work needs runner settings".into()))?
                            .to_owned(),
                        picked: OnceCell::new(),
                    },
                ),
                None => (Line::given(command), None, false, ManualStart::Unmetered),
            };
            Ok(WorkerPlan {
                clone: match origins {
                    None => None,
                    Some(mut origins) => {
                        // A clone made by hand takes every object from the origin.
                        origins.references = References::default();
                        let origins = CloneOrigins {
                            origins,
                            lanes: lanes.to_owned(),
                        };
                        Some(match missing {
                            true => WorkerClone::AfterClaim(origins),
                            false => WorkerClone::Pending {
                                origins,
                                origin: git::git(
                                    &dir,
                                    &["config", "--local", "--get", "remote.origin.url"],
                                )?,
                            },
                        })
                    }
                },
                dir,
                command,
                kit,
                also,
                adopts: row.head().adopts,
                start,
            })
        }
        (dir, origins, chosen) => {
            let engines = chosen.err().unwrap_or_default();
            Err(Error::WorkerSettings {
                lane: lane.clone(),
                problems: [
                    dir.err().map(str::to_owned),
                    origins.err().map(|error| error.to_string()),
                ]
                .into_iter()
                .flatten()
                .chain(engines.commands)
                .chain(engines.accounts)
                .collect(),
            })
        }
    }
}

struct Ship<'a> {
    origins: &'a Origins,
    logs: PathBuf,
    landings: &'a Landings,
    /// How many ships the lane may run at once.
    capacity: usize,
}

enum Ready<'a> {
    Model(Model<'a>),
    Ship(Ship<'a>),
}

/// A selected engine needs one permission before it can launch. Ship needs none.
enum Worker<'a, P = Permission> {
    Model(&'a Model<'a>, &'a Engine, P),
    Ship(&'a Ship<'a>),
}

impl Worker<'_, ()> {
    fn provider(&self) -> Option<Provider> {
        match self {
            Self::Model(_, engine, ()) => Some(engine.provider),
            Self::Ship(_) => None,
        }
    }
}

impl Worker<'_> {
    fn permission(&self) -> Option<&Permission> {
        match self {
            Self::Model(_, _, permission) => Some(permission),
            Self::Ship(_) => None,
        }
    }

    fn logs(&self) -> &Path {
        match self {
            Self::Model(model, ..) => &model.logs,
            Self::Ship(ship) => &ship.logs,
        }
    }
}

struct PendingStart<'a, 's> {
    plan: &'s mut PlannedLane<'a>,
    card: &'a str,
    worker: Worker<'s>,
    launch: Id,
    start: tracing::Span,
    trace: telemetry::Reserved,
    opportunity: u64,
    setup: Starts,
}

impl PendingStart<'_, '_> {
    async fn record(self, epoch: &Id, run: api::Client) -> (Self, Option<u64>, Result<(), Error>) {
        let mut reserved_at = None;
        let reserve = |at| reserved_at = Some(at);
        let confirmed = self
            .trace
            .scope(confirm_start(
                epoch,
                &self.plan.row.lane,
                &self.launch,
                reserve,
                run,
                &self.start,
            ))
            .await;
        (self, reserved_at, confirmed)
    }
}

struct Model<'a> {
    origins: &'a Origins,
    lanes: &'a Path,
    worktrees: PathBuf,
    /// Where a retried card's earlier attempt can be.
    attempt_roots: Vec<PathBuf>,
    logs: PathBuf,
    /// The lane's first engine, then those in `also`.
    engines: Vec<Engine>,
    direct: bool,
}

/// One engine of a lane, with what starting a worker on it needs.
struct Engine {
    kit: Kit,
    /// One of the lane's `also` engines, not its first.
    also: bool,
    command: Line,
    provider: Provider,
}

/// Why some of a lane's engines can't start, each said once.
#[derive(Default)]
struct EngineProblems {
    commands: Vec<String>,
    accounts: Vec<String>,
}

/// Each engine of a lane, ready to start, or what is wrong with any that can't.
fn engines(
    settings: Option<&Settings>,
    rows: &[types::EngineRow],
    permissions: &Result<permissions::File, Error>,
) -> Result<Vec<Engine>, EngineProblems> {
    let mut engines = Vec::new();
    let mut problems = EngineProblems::default();
    // Two engines may share a harness, or a model at different efforts.
    let once = |said: &mut Vec<String>, problem: String| {
        if !said.contains(&problem) {
            said.push(problem);
        }
    };
    for (index, engine) in rows.iter().enumerate() {
        let harness = &engine.harness;
        let command = match settings {
            Some(settings) => settings
                .command(harness, &engine.model, &engine.effort, permissions)
                .map(|command| (settings.engine_kit(engine), command)),
            None => Err(Unfilled::NoCommand {
                harness: harness.clone(),
            }),
        };
        match (command, Provider::of(harness)) {
            (Ok((kit, command)), Ok(provider)) => engines.push(Engine {
                kit,
                also: index > 0,
                command,
                provider,
            }),
            (command, provider) => {
                if let Err(why) = command {
                    once(&mut problems.commands, why.to_string());
                }
                if let Err(problem) = provider {
                    let problem = match rows.len() {
                        1 => problem,
                        _ => format!("harness {harness}: {problem}"),
                    };
                    once(&mut problems.accounts, problem);
                }
            }
        }
    }
    if problems.commands.is_empty() && problems.accounts.is_empty() {
        Ok(engines)
    } else {
        Err(problems)
    }
}

impl<'a> Model<'a> {
    fn lane(config: &'a Config, lane: &str) -> Result<Self, Error> {
        let Some(table_row @ types::LaneRow::ModelLane(row)) = config.table.row(lane) else {
            return Err(unrun_script(&config.table, lane)
                .unwrap_or_else(|| Error::Input("no model row in the lane table".to_owned())));
        };
        let settings = &config.runner;
        let rows = table_row.engines();
        let engines = engines(Some(settings), &rows, &config.permissions);
        let models: BTreeSet<&str> = rows.iter().map(|engine| engine.model.as_str()).collect();
        let unpriced = models
            .into_iter()
            .filter_map(|model| settings.unpriced(model))
            .collect::<Vec<_>>();
        match engines {
            Ok(engines) if unpriced.is_empty() => Ok(Self {
                origins: &config.origins,
                lanes: &config.lanes,
                worktrees: config.folders.worktrees(lane),
                attempt_roots: (config.table.body.lanes.iter())
                    .filter(|row| matches!(row, types::LaneRow::ModelLane(_)))
                    .map(|row| row.head().name.as_str())
                    .filter(|name| !same(name, MERGE))
                    .map(|name| config.folders.worktrees(name))
                    .collect(),
                logs: config.folders.logs(lane),
                engines,
                direct: row.lane.adopts,
            }),
            engines => {
                let engines = engines.err().unwrap_or_default();
                let said = [engines.commands, engines.accounts, unpriced];
                Err(Error::Input(said.concat().join(", ")))
            }
        }
    }

    async fn select(&self, epoch: &Id, lane: &str, card: &str) -> Option<&Engine> {
        if self.engines.len() == 1 {
            return self.engines.first();
        }
        let read = tracing::info_span!("model", lane, card);
        match start_read(|| history::standing(epoch, card))
            .instrument(read)
            .await
        {
            Ok(view) => Some(&self.engines[self.engine_of(lane, &view)]),
            Err(error) => {
                tracing::info!(
                    lane,
                    card,
                    "cm run: cannot read the model {card} names, so it waits for the next pass: {error}"
                );
                None
            }
        }
    }

    fn engine_of(&self, lane: &str, view: &types::CardView) -> usize {
        let models = self.engines.iter().map(|engine| engine.kit.model.as_str());
        lanes::engine_of(models, lane, view)
    }

    fn spawn(
        &self,
        (epoch, cm): (&Id, &Path),
        (lane, card): (&str, &str),
        (launch, engine, login, watch): (&Id, &Engine, &Login, Watch),
        clone: &Path,
        note: Option<&str>,
        history: &History,
    ) -> Result<(), Error> {
        fs::create_dir_all(&self.logs).map_err(|e| Error::io(&self.logs, e))?;
        let status = setup::path(&self.logs, launch);
        let status = std::path::absolute(&status).map_err(|e| Error::io(&status, e))?;
        let mut command = worker_command(epoch, cm)?;
        command.arg("work");
        for log in history.pending(lane) {
            let path = std::path::absolute(log).map_err(|error| Error::io(log, error))?;
            command.arg("--after-start").arg(path);
        }
        if self.direct {
            command.arg("--direct");
        } else if !same(lane, MERGE) {
            for root in &self.attempt_roots {
                let path = std::path::absolute(root).map_err(|e| Error::io(root, e))?;
                command.arg("--attempts-in").arg(path);
            }
        }
        let origins = CloneOrigins {
            origins: self.origins.clone(),
            lanes: std::path::absolute(self.lanes).map_err(|e| Error::io(self.lanes, e))?,
        };
        let arg = serde_json::to_string(&origins)
            .map_err(|e| Error::Input(format!("could not pass clone origins to cm work: {e}")))?;
        command.arg("--clone-origins").arg(arg);
        if let Some(note) = note {
            command.args(["--start-note", note]);
        }
        let kit = serde_json::to_string(&engine.kit)
            .map_err(|e| Error::Input(format!("passing the kit to cm work: {e}")))?;
        command.args(["--runner-kit", &kit]);
        if engine.also {
            command.arg("--also-engine");
        }
        permissions::hand_over(&engine.command, self.lanes, &mut command)?;
        command
            .arg("--refusal")
            .arg(watch.argument()?)
            .arg("--setup-status")
            .arg(&status)
            .arg("--worktree")
            .arg(clone)
            .args([
                "--lane",
                lane,
                "--launch",
                launch.as_str(),
                "--card",
                card,
                "--",
            ])
            .args(&engine.command.args);
        login.give(&mut command);
        detach(
            command,
            "cm work",
            &self.logs,
            launch,
            Some((&login.account().to_string(), &engine.kit)),
        )
    }
}

fn worker_command(epoch: &Id, cm: &Path) -> Result<Spec, Error> {
    let tokens = tokens::root()?;
    let tokens = std::path::absolute(&tokens).map_err(|e| Error::io(&tokens, e))?;
    let mut command = Spec::new(cm);
    command
        .args(["--epoch", epoch.as_str()])
        .env("CM_TOKEN_DIR", tokens)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    Ok(command)
}

fn detach(
    mut command: Spec,
    name: &str,
    logs: &Path,
    launch: &Id,
    model: Option<(&str, &Kit)>,
) -> Result<(), Error> {
    let log_path = log_path(logs, launch);
    let open = || {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| Error::io(&log_path, e))
    };
    let log = open()?;
    // The worker inherits the lock on its log until it exits. A new loop
    // process can tell whether the worker is still setting up after a restart.
    // An unlocked log would tell the next pass this worker already exited.
    log.try_lock()
        .map_err(|error| Error::io(&log_path, error.into()))?;
    // Its harness, and what that leaves running, inherit its stderr. A clone would give them
    // the lock too, and the worker would seem to live as long as they do.
    let stderr = open()?;
    command.env(RUN_WORKER_LAUNCH, launch.as_str());
    let account = model.map(|(account, _)| account);
    telemetry::runner_child(&mut command, account, launch, &log_path);
    let pid = command.detached(log, stderr).map_err(|e| Error::Tool {
        command: name.to_owned(),
        why: e.to_string(),
    })?;
    let kit = model.map(|(_, kit)| kit);
    tracing::info!(
        pid,
        log_path = ?log_path,
        harness = kit.map(|kit| kit.harness.as_str()),
        model = kit.map(|kit| kit.model.as_str()),
        effort = kit.map(|kit| kit.effort.as_str()),
        "agent launched"
    );
    Ok(())
}

/// Git accepts both URLs and SSH addresses of the form `[user@]host:path`.
/// A slash before the first colon makes a relative argument a local path.
pub(crate) fn absolute_or_remote(origin: &str) -> bool {
    Path::new(origin).is_absolute()
        || origin
            .split_once(':')
            .is_some_and(|(host, path)| !host.is_empty() && !host.contains('/') && !path.is_empty())
}

pub(crate) fn has_inline_credentials(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if scheme.contains('/') {
        return false;
    }
    let scheme = scheme
        .rsplit("::")
        .next()
        .unwrap_or(scheme)
        .to_ascii_lowercase();
    let rest = match scheme.as_str() {
        "http" | "https" => rest.trim_start_matches('/'),
        _ => rest,
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let Some((user, _)) = authority.rsplit_once('@') else {
        return false;
    };
    // HTTP can use a token as the username alone. Git's SSH transports use a login name.
    !matches!(scheme.as_str(), "ssh" | "git+ssh" | "ssh+git") || user.contains(':')
}

fn fill(arg: &str, model: &str, effort: &str) -> String {
    let mut filled = String::with_capacity(arg.len());
    for part in arg.split_inclusive('}') {
        if let Some(prefix) = part.strip_suffix("{model}") {
            filled.push_str(prefix);
            filled.push_str(model);
        } else if let Some(prefix) = part.strip_suffix("{effort}") {
            filled.push_str(prefix);
            filled.push_str(effort);
        } else {
            filled.push_str(part);
        }
    }
    filled
}

/// Poll through the first send while its checks are fresh. Queuing an unpolled
/// future would let setup of another lane intervene between the checks and send.
async fn begin<T>(request: impl Future<Output = T>) -> impl Future<Output = T> {
    let mut request = Box::pin(request);
    match futures_util::poll!(&mut request) {
        std::task::Poll::Ready(reply) => Either::Left(std::future::ready(reply)),
        std::task::Poll::Pending => Either::Right(request),
    }
}

async fn confirm_start(
    epoch: &Id,
    lane: &str,
    launch: &Id,
    reserve: impl FnOnce(u64),
    run: api::Client,
    start: &tracing::Span,
) -> Result<(), Error> {
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let sent_at = tokens::now();
    let mut retried = false;
    let mut first = Some(run);
    let attempt = || {
        let run = match first.take() {
            Some(run) => run,
            None => with(epoch, "run")?,
        };
        let body = &body;
        Ok(
            async move { call!(run, record_start, epoch.as_str(), lane, body) }
                .instrument(start.clone()),
        )
    };
    let reply = api::retrying(attempt, || retried = true, start).await;
    // A refusal on a retry cannot rule out an earlier write under this launch.
    if retried
        || !matches!(
            &reply,
            Err(Error::Refused(_) | Error::Token(_) | Error::Upgrade { .. })
        )
    {
        reserve(sent_at);
    }
    let started = reply?;
    if !same(&started.launch, launch.as_str()) || !same(&started.lane, lane) {
        return Err(Error::BadReply {
            operation: "record_start",
            why: format!(
                "confirmed launch {} on lane {}, expected {launch} on {lane}",
                started.launch, started.lane
            ),
        });
    }
    Ok(())
}

fn launch_worker(
    ctx: &Ctx,
    (epoch, cm): (&Id, &Path),
    (lane, card): (&str, &str),
    worker: &Worker<'_>,
    (launch, refusals): (&Id, &Refusals),
    (events, history): (&[types::Logged], &History),
) -> Result<(), Error> {
    let (model, engine, login) = match worker {
        Worker::Ship(Ship {
            origins,
            logs,
            landings,
            ..
        }) => {
            fs::create_dir_all(logs).map_err(|e| Error::io(logs, e))?;
            let mut command = worker_command(epoch, cm)?;
            command
                .args(["ship-worker", "--launch", launch.as_str(), "--card", card])
                .arg("--setup-status")
                .arg(setup::path(logs, launch));
            let arg = serde_json::to_string(landings)
                .map_err(|e| Error::Input(format!("could not pass ship settings: {e}")))?;
            command.arg("--landings").arg(arg);
            let arg = serde_json::to_string(origins)
                .map_err(|e| Error::Input(format!("could not pass ship origins: {e}")))?;
            command.arg("--origins").arg(arg);
            let started = serde_json::json!({"lane": lane, "launch": launch, "card": card});
            detach(command, "cm ship-worker", logs, launch, None)?;
            if let Err(error) = ctx.show(&started, || {
                format!("lane={lane} launch={launch} card={card} checkout=after-claim")
            }) {
                tracing::info!("cm run: starts: {lane} launch={launch} card={card}: {error}");
            }
            return Ok(());
        }
        Worker::Model(model, engine, permission) => (model, engine, &permission.login),
    };
    let clone = model.worktrees.join(launch.as_str());
    let clone = std::path::absolute(&clone).map_err(|e| Error::io(&clone, e))?;
    let warning = reviews::warning(card, events);
    let note = warning
        .as_ref()
        .filter(|warning| !warning.noted)
        .map(|warning| warning.line.as_str());
    model.spawn(
        (epoch, cm),
        (lane, card),
        (
            launch,
            engine,
            login,
            refusals.watch(launch, login.account(), &model.logs)?,
        ),
        &clone,
        note,
        history,
    )?;
    if let Some(warning) = warning {
        tracing::warn!("{}", warning.line);
    }
    let profile = match login {
        Login::Codex => None,
        Login::Claude(profile) => Some(profile.name.as_str()),
    };
    let clone = clone.display().to_string();
    if let Err(error) = ctx.show(
        &serde_json::json!({"lane": lane, "launch": launch, "card": card, "profile": profile, "clone": clone}),
        || format!("lane={lane} launch={launch} card={card} profile={} clone={clone}", profile.unwrap_or("-")),
    ) {
        tracing::info!("cm run: starts: {lane} launch={launch} card={card}: {error}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_pass_intervals_are_rounded_up_to_ten_seconds() {
        for (requested, seconds) in [(1, 10), (10, 10), (60, 60)] {
            assert_eq!(interval(requested), Duration::from_secs(seconds));
        }
    }

    fn limit(settings: &Settings, lane: &str) -> usize {
        match settings.ceiling(lane) {
            Ok(Hourly::Limit(limit)) => limit.get(),
            Ok(Hourly::Paused(why)) => panic!("{lane}: {why}"),
            Err(error) => panic!("{lane}: {error}"),
        }
    }

    #[test]
    fn a_ceiling_of_zero_pauses_its_lane_alone() {
        let parse = |text: &str| {
            parse_settings(text.to_owned()).unwrap_or_else(|(_, error)| panic!("{text}: {error}"))
        };
        for run in ["", "[run]\nceiling = 0\n"] {
            let settings = parse(&format!("{run}[lanes.one]\nceiling = 0\n[lanes.two]\n"));
            let Ok(Hourly::Paused(why)) = settings.ceiling("ONE") else {
                panic!("{run}: not paused");
            };
            assert_eq!(why, "paused by the settings: ceiling = 0 under [lanes.one]");
            assert!(!matches!(settings.ceiling("two"), Ok(Hourly::Paused(_))));
        }
        // Two tables that name one lane don't agree, so neither is taken at its word.
        let settings = parse("[lanes.one]\nceiling = 0\n[lanes.ONE]\nceiling = 0\n");
        assert!(settings.ceiling("one").is_err());
    }

    #[test]
    fn identifies_bad_ceiling_lines_without_abandoning_other_settings() {
        for line in [
            "ceiling 2",
            "ceiling: 2",
            "'ceiling': 2",
            "ceiling =",
            "ceiling = [",
            "ceiling = 2e",
            "ceiling = \"two",
            "ceiling = 9999999999999999999999",
            "ceiling = -1",
            "ceiling = true",
            "ceiling = \"2\"",
            "ceiling = 2\nceiling = 3",
        ] {
            let text = format!("[lanes.\"one.build\"]\n{line}\n[lanes.two]\nceiling = 4\n");
            let settings =
                parse_settings(text).unwrap_or_else(|(_, error)| panic!("{line}: {error}"));
            assert!(settings.ceiling("ONE.build").is_err(), "{line}");
            assert_eq!(limit(&settings, "two"), 4, "{line}");
            assert_eq!(limit(&settings, "default"), 6, "{line}");
        }
        for text in [
            "lanes.one.ceiling =\n[lanes.two]\nceiling = 4\n",
            "[lanes]\none.ceiling =\n[lanes.two]\nceiling = 4\n",
            "[lanes]\none.ceiling: 2\n[lanes.two]\nceiling = 4\n",
        ] {
            let settings = parse_settings(text.to_owned()).unwrap();
            assert!(settings.ceiling("one").is_err());
            assert_eq!(limit(&settings, "two"), 4);
        }
        assert!(parse_settings("[lanes.one]\nceiling_extra: 2".to_owned()).is_err());
    }

    #[test]
    fn the_ship_lane_says_how_long_a_direct_landing_waits() {
        for (line, minutes) in [("", 45), ("direct_wait_minutes = 10\n", 10)] {
            let text = format!("[lanes.ship]\n{line}");
            let settings = parse_settings(text).unwrap_or_else(|(_, error)| panic!("{error}"));
            assert_eq!(settings.landings().unwrap().wait_minutes, minutes);
        }
    }

    #[test]
    fn ship_repositories_that_clash_are_reported_together() {
        let text = "[lanes.ship]\n[lanes.ship.repositories.'O/Trail']\nsummary = 'CI'\n[lanes.ship.repositories.'o/trail']\nsummary = 'ci'\n[lanes.build]\ndirect_wait_minutes = 3\n";
        let Ok(settings) = parse_settings(text.to_owned()) else {
            panic!("the settings do not read");
        };
        let Err(error) = settings.landings() else {
            panic!("two entries for one repository read as one");
        };
        let said = error.to_string();
        assert!(
            said.contains("\"o/trail\" names the same repository as \"O/Trail\""),
            "{said}"
        );
        assert!(
            said.contains(
                "lane \"build\": repositories and direct_wait_minutes belong under [lanes.ship]"
            ),
            "{said}"
        );
    }
}

#[cfg(test)]
mod settings_tests {
    use super::*;

    fn assert_settings_error(text: &str, expected: &str) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.toml");
        fs::write(&path, text).unwrap();
        let Err(error) = read_settings(&path) else {
            panic!("expected invalid settings");
        };
        assert_eq!(error.to_string(), format!("{}: {expected}", path.display()));
    }

    #[test]
    fn invalid_spend_limits_are_reported_with_bad_prices() {
        for value in ["-1", "inf", "-inf", "nan"] {
            assert_settings_error(
                &format!(
                    "[run]\nspend_limit_usd = {value}\n[prices.example]\ninput = -1\ncached_input = 0\ncache_write = 0\noutput = 0"
                ),
                "prices.example.input must be finite and non-negative, run.spend_limit_usd must be finite and non-negative",
            );
        }
    }

    #[test]
    fn unquoted_origin_on_line_five() {
        assert_settings_error(
            "[lanes.first]\norigin = '/first'\n\n[lanes.second]\norigin = /tmp/x",
            "line 5, column 10: string values must be quoted, expected literal string",
        );
    }

    #[test]
    fn numeric_profiles() {
        assert_settings_error(
            "[lanes.build]\nprofiles = 98765",
            "Delete `profiles` under [lanes.build]\nThe API order is provider-wide. Conflicting lists cannot be reproduced",
        );
    }

    #[test]
    fn every_retired_key_is_refused_in_one_message_whatever_it_holds() {
        assert_settings_error(
            "[lanes.build]\norigin = 'https://secret@example.invalid/r'\nworktrees = 5\nlogs = ''\nprofile = 98765\n[lanes.ship]\ncheckout = '/w'\nlogs = 'l'\n[adjudicate]\nlogs = []\nsessions = 's'\n[adjudicate.epochs.demo]\nharness = 'h'\nmodel = 'm'\neffort = 'e'\nprofile = 'p'",
            "cm clones a repository from the address its name makes, so a lane has no `origin` or `checkout`. Delete these lines: `origin` under [lanes.build], `checkout` under [lanes.ship]. \
             cm keeps a lane's clones in trees.noindex/<lane> and its logs in logs/<lane>, beside the settings file. Delete these lines: `worktrees` under [lanes.build], `logs` under [lanes.build], `logs` under [lanes.ship]. \
             cm keeps adjudication logs in adjudicate/logs and its sessions in adjudicate/sessions, beside the settings file. Delete these lines: `logs` under [adjudicate], `sessions` under [adjudicate]. \
             The API orders Claude logins provider-wide. Delete these lines: `profile` under [lanes.build], `profile` under [adjudicate.epochs.demo]",
        );
        for (table, key, why) in [
            (
                "lanes.build",
                "origin",
                "so a lane has no `origin` or `checkout`. Delete",
            ),
            ("lanes.build", "worktrees", "in trees.noindex/<lane>"),
            ("adjudicate", "sessions", "in adjudicate/sessions"),
            ("lanes.build", "profile", "The API orders Claude"),
        ] {
            let Ok(settings) = parse_settings(format!("[{table}]\n{key} = 'x'")) else {
                panic!("{key} does not read");
            };
            let said = settings.retired().unwrap();
            assert!(said.contains(why), "{said}");
            assert!(
                said.ends_with(&format!("these lines: `{key}` under [{table}]")),
                "{said}"
            );
            assert_eq!(said.matches("these lines").count(), 1, "{said}");
        }
    }

    #[test]
    fn a_ship_repositorys_direct_and_workflows_are_refused_together_whatever_they_hold() {
        const WHY: &str = "ship lands a repository directly when its main holds .cm-direct.toml, which names the repository and the `workflows` to wait for, so the settings have no `direct` or `workflows`. Delete these lines:";
        for (text, lines) in [
            (
                "[lanes.ship.repositories.'o/r']\ndirect = false",
                r#"`direct` under [lanes.ship.repositories."o/r"]"#,
            ),
            (
                "[lanes.ship.repositories.'o/r']\nsummary = 'CI'\nworkflows = []",
                r#"`workflows` under [lanes.ship.repositories."o/r"]"#,
            ),
            (
                "[lanes.ship.repositories.'o/a']\ndirect = true\nworkflows = ['CI']\n[lanes.ship.repositories.'o/b']\ndirect = 1",
                r#"`direct` under [lanes.ship.repositories."o/a"], `workflows` under [lanes.ship.repositories."o/a"], `direct` under [lanes.ship.repositories."o/b"]"#,
            ),
        ] {
            assert_settings_error(text, &format!("{WHY} {lines}"));
        }
    }

    #[test]
    fn string_repositories() {
        assert_settings_error(
            "repositories = '/private'",
            "line 1, column 16: invalid type, expected a map",
        );
    }

    #[test]
    fn duplicate_repository_key() {
        assert_settings_error(
            "[repositories]\n\"a/x\" = '/first'\n  \"a/x\" = '/second'",
            "line 3, column 3: duplicate key \"a/x\"",
        );
    }

    #[test]
    fn settings_column_counts_characters() {
        assert_settings_error(
            "# café\r\nrepositories = { \"é/猫\" = /tmp/x }",
            "line 2, column 26: string values must be quoted, expected literal string",
        );
    }
}
