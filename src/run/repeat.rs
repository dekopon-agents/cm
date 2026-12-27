//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

mod adjudicate;
mod check;
mod cleanup;
mod ended;
mod image;
mod interrupt;
mod named;
mod step_over;
mod word;

pub(super) use interrupt::Interrupt;
use named::Scope;
pub(super) use named::lock_file;

pub(crate) use adjudicate::AdjudicateWorker;
pub(crate) use check::CheckDraft;

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, OpenOptions};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use time::OffsetDateTime;
use tracing::Instrument;

use super::gauge::{
    self, Account, Allows, Gate, Next, Override, Permission, Reserve, ResetTime, Why,
};
use super::history::{self, Budget, Targets};
use super::login::{Logins, Probe};
use super::release::{self, PrepareError};
use super::setup::{History, Lanes as SetupLanes, Starts, log_path};
use super::ship::Landings;
use super::wait::{Idle, Notices, Read};
use super::{
    DEFAULT_CEILING, DemandTime, LaneFault, Mode, RUN_WORKER_LAUNCH, SHIP, last_fault,
    refusal::{Refusals, Watch},
    reviews, stamp,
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
use crate::spend::{Kit, Price};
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
    Duration::from_secs(every)
}

/// Whether anything this loop started is still running. Between passes only, as it reaps.
fn working() -> bool {
    spawn::reap_detached().unwrap_or_else(|cause| {
        tracing::warn!("cm run: reaping agents: {cause}");
        true
    })
}

pub(super) async fn run(
    ctx: &Ctx,
    epoch: &Id,
    inputs: super::LoopInputs,
    work: super::Work,
) -> Result<(), Error> {
    let super::LoopInputs {
        every,
        key,
        lanes,
        settings,
    } = &inputs;
    let (every, key) = (*every, key.as_path());
    CardFiles::beside(lanes)?;
    git::resets_push_urls(Path::new("."))?;
    let dir = setup::state_dir(epoch)?;
    let (mut scope, refreshes) = match work {
        super::Work::Standing { refresh_from_brew } => (Scope::Standing, refresh_from_brew),
        super::Work::Motorcade { cards, word } => {
            (Scope::motorcade(&dir, epoch, cards, &word).await?, false)
        }
    };
    let mut starting = true;
    let mut waiting = named::Waiting::default();
    let mut interrupt = Interrupt::listen()?;
    let started = image::start(&dir, epoch, &inputs, refreshes, &mut interrupt).await?;
    let Some((cm, mut refresh)) = started else {
        if interrupt.draining() {
            scope.drained();
        }
        return Ok(());
    };
    let running = image::running()?;
    let every = interval(every);
    let mut setups = SetupLanes::default();
    let mut refusals = Refusals::open(&dir, settings)?;
    let mut traces = Traces::open(&dir, settings)?;
    let mut history = History::open(epoch)?;
    let status = super::Status::path(settings);
    let mut notices = Notices::new(epoch, &dir, &status)?;
    let mut idle = Idle::default();
    let mut stepped_over = step_over::SteppedOver::default();
    let mut targets = Targets::default();
    let mut registered = BTreeSet::new();
    let mut cleanup = cleanup::Progress::default();
    let mut outbox_unreadable = false;
    let mut releasers = BTreeMap::<String, release::Releaser>::new();
    let mut word = word::Word::default();
    let mut pass = 0;
    while !interrupt.wait(Duration::ZERO).await {
        // Counts a held pass too: a release watches only from one pass to the next.
        pass += 1;
        let tick = release::Tick {
            pass,
            every,
            running,
        };
        let pass_lock = if matches!(scope, Scope::Standing) {
            let Some(lock) = named::standing_pass(&dir)? else {
                // No pass can record how its work ended. The motorcade's own passes do, but for
                // a deploy check's answer: that waits here for a pass of this loop.
                let unheard = releasers.values().any(release::Releaser::unheard);
                if !working() && !unheard && interrupt.draining() {
                    scope.drained();
                    break;
                }
                let left = waiting.look(&dir, epoch, || notices.waiting(&status))?;
                // A long motorcade must not look like a dead loop.
                word.say(epoch, None, &mut interrupt).await;
                if interrupt.rest(every.min(left)).await {
                    break;
                }
                continue;
            };
            waiting = named::Waiting::default();
            Some(lock)
        } else {
            None
        };
        let draining = interrupt.draining();
        // Nothing starts in a drain, so once all of it has ended, one more pass records how. A
        // deploy check still unanswered is a request of this process, not a child.
        let asking = releasers.values().any(release::Releaser::asking);
        let last = draining && !working() && !asking;
        let began = Instant::now();
        let timer = PassTimer(began);
        let pass_time = SystemTime::now();
        // Refuse invalid release settings or old state before any work at boot. A bad
        // edit after startup must not stop token renewal or unrelated workers.
        let mut runner =
            read_settings(settings).map_err(|error| Error::Input(format!("settings: {error}")));
        let release_table = runner
            .as_mut()
            .ok()
            .and_then(|runner| runner.release.take());
        let no_release = runner.is_ok() && release_table.is_none();
        let named: Vec<String> = (release_table.iter().flatten())
            .filter(|(_, row)| row.is_table())
            .map(|(name, _)| name.clone())
            .collect();
        let mut unprepared = None;
        let releases = if matches!(scope, Scope::Standing) && (starting || release_table.is_some())
        {
            match release::prepare(&dir, release_table) {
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
        let table = read_lanes(lanes).map_err(|error| Error::Input(format!("lanes: {error}")));
        // Even an unreadable table must not prevent renewal of existing tokens.
        let rows = table.as_ref().map_or(&[][..], |t| t.body.lanes.as_slice());
        if let Err(error) = renew(key, epoch, rows) {
            if matches!(scope, Scope::Named(_)) {
                return Err(Error::Input(format!("cm run: renewal: {error}")));
            }
            tracing::info!("cm run: renewal: {error}");
        }
        if starting && let Scope::Named(family) = &scope {
            family.validate(epoch).await?;
        }
        starting = false;
        tracing::info!("cm run: pass at {}", stamp(tokens::now()));
        if interrupt.wait(Duration::ZERO).await {
            break;
        }
        let config = table.and_then(|table| Config::read((lanes, table), settings, runner?));
        let adjudicator = config
            .as_ref()
            .ok()
            .and_then(|c| c.runner.adjudicate.as_ref())
            .and_then(|table| table.kit(epoch))
            .map(|_| (epoch, key));
        let retry = crate::spend::retry(adjudicator).await;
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
        // A temporary settings error, or a new log directory, does not make
        // previously observed clone failures eligible for the watchdog.
        if let Ok(config) = &config {
            notices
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
        let mut ship_gates = None;
        let pass = Pass {
            scope: &mut scope,
            config: config.as_ref(),
            notices: &mut notices,
            idle: &mut idle,
            stepped_over: &mut stepped_over,
            account_holds: BTreeSet::new(),
            named_blocks: BTreeMap::new(),
            targets: &mut targets,
            interrupt: &mut interrupt,
            setups: &mut setups,
            history: &mut history,
            refusals: &mut refusals,
            setup_holds: &mut setup_holds,
            cleanup: &mut cleanup,
            ship_gates: &mut ship_gates,
            began: pass_time,
            every,
            key,
            cm: &cm,
        };
        telemetry::unattributed(super::pass(ctx, epoch, Mode::Loop(pass))).await?;
        traces.refresh();
        let overrides = |name: &str| {
            let accounts = &config.as_ref().ok()?.accounts;
            Some((accounts.gauge_override.get(name)?, accounts.reserve(name)))
        };
        // Do not delay starts for a profile nobody needed. A gauge reading
        // already checked its own profile, so only idle checks can be due.
        if let Ok(config) = &config {
            for account in config.claude_accounts(epoch) {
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
        notices.publish(&status, overrides)?;
        if matches!(scope, Scope::Finished) {
            break;
        }
        setups.print_holds(&mut setup_holds);
        // After the pass's starts, so the release never delays a worker. The status is written
        // again after it, so what the pass found is told now and not a pass later.
        if matches!(scope, Scope::Standing) && config.is_ok() {
            if let Some((settings, mut files)) = releases {
                let names: Vec<&str> = settings.iter().map(|s| s.name.as_str()).collect();
                notices.status.releases.keep(&names);
                word.keep(&names);
                for release in &settings {
                    if interrupt.wait(Duration::ZERO).await {
                        break;
                    }
                    // The next loop begins it. What `cm watch` was told of it stands.
                    if interrupt.draining() && !files.in_flight(&release.name) {
                        continue;
                    }
                    let passed = releasers
                        .entry(release.name.clone())
                        .or_default()
                        .pass(
                            tick,
                            &mut interrupt,
                            epoch,
                            release,
                            &settings,
                            Path::new("."),
                            &mut files,
                        )
                        .instrument(tracing::info_span!("release", name = %release.name))
                        .await;
                    let now = tokens::now();
                    let release::Passed { row, newest, live } = passed;
                    let stands = (notices.status.releases).observe(&release.name, row, now);
                    word.passed(&release.name, stands, newest, live, now);
                }
            } else if no_release {
                notices.status.releases.keep(&[]);
                word.keep(&[]);
            } else if let Some(why) = unprepared {
                let now = tokens::now();
                let rows = notices.status.releases.unprepared(named, &why, now);
                word.unprepared(rows, now);
            }
            notices.publish(&status, overrides)?;
        }
        drop(timer);
        drop(pass_lock);
        // Last, so it holds up nothing of the pass.
        if matches!(scope, Scope::Standing) && !interrupt.stopped() {
            word.say(epoch, ship_gates, &mut interrupt).await;
        }
        if last && !interrupt.stopped() {
            scope.drained();
            break;
        }
        let rest = if interrupt.draining() && !draining {
            // The drain began during this pass, so the next can already be the last.
            Duration::ZERO
        } else {
            every
        };
        let stopped = match &mut refresh {
            Some(refresh) => refresh.between_passes(&mut interrupt, began, rest).await,
            None => interrupt.rest(rest.saturating_sub(began.elapsed())).await,
        };
        if stopped {
            break;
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
            let releases = release::prepare(&setup::state_dir(epoch)?, runner.release.take());
            if let Err(PrepareError::Invalid(error) | PrepareError::Journal(error)) = releases {
                problems.push(format!("release: {error}"));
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
    ctx.show(&serde_json::json!({"accepted": true}), || {
        "this cm can start the loop with these arguments, settings and lanes".to_owned()
    })
}

fn renew(key: &Path, epoch: &Id, rows: &[types::LaneRow]) -> Result<(), Error> {
    let key = tokens::read_key(key)?;
    tokens::renew(&key, epoch, 6 * 3600)?;
    let dir = tokens::folder(epoch)?;
    // A person row takes precedence even if it follows a model or script with the same ID.
    let mut excluded = BTreeSet::from([crate::lanes::DISPUTES, "mac", "admin"].map(String::from));
    for row in rows {
        if let types::LaneRow::PersonLane(row) = row {
            excluded.insert(row.lane.name.to_ascii_lowercase());
        }
    }
    for row in rows {
        let name = match row {
            types::LaneRow::ModelLane(row) => row.lane.name.as_str(),
            types::LaneRow::ScriptLane(row) if same(&row.lane.name, SHIP) => SHIP,
            _ => continue,
        };
        if excluded.contains(&name.to_ascii_lowercase()) {
            continue;
        }
        let grant = tokens::Grant::Work {
            epoch: epoch.clone(),
            lane: name.parse().map_err(Error::Input)?,
        };
        let path = dir.join(format!("{name}.jwt"));
        if !path.try_exists().map_err(|e| Error::io(&path, e))? {
            tokens::mint(&key, epoch, &grant, name, tokens::RENEWED)?;
            tracing::info!(lane = name, "work token minted");
        }
    }
    Ok(())
}

pub(super) struct Pass<'a> {
    scope: &'a mut Scope,
    config: Result<&'a Config, &'a Error>,
    notices: &'a mut Notices,
    idle: &'a mut Idle,
    stepped_over: &'a mut step_over::SteppedOver,
    account_holds: BTreeSet<String>,
    named_blocks: BTreeMap<String, String>,
    targets: &'a mut Targets,
    interrupt: &'a mut Interrupt,
    setups: &'a mut SetupLanes,
    history: &'a mut History,
    refusals: &'a mut Refusals,
    setup_holds: &'a mut BTreeSet<String>,
    cleanup: &'a mut cleanup::Progress,
    /// The ship gates on the board, once a pass read it.
    ship_gates: &'a mut Option<Vec<String>>,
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
    accounts: AccountEntries,
}

/// The loop's folders, beside its settings file.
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

    fn adjudicator_logs(&self) -> PathBuf {
        self.0.join("adjudicate/logs")
    }

    fn adjudicator_sessions(&self) -> PathBuf {
        self.0.join("adjudicate/sessions")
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
        match Login::<String>::read(account) {
            Ok(login) => self.observe(account, &Probe::ask(login.dir())),
            Err(error) => tracing::debug!(%account, %error, "cannot check login"),
        }
    }
}

impl Config {
    fn claude_accounts(&self, epoch: &Id) -> BTreeSet<Account<'_>> {
        let mut accounts = BTreeSet::new();
        for row in &self.table.body.lanes {
            let lane = &row.head().name;
            if matches!(row, types::LaneRow::ModelLane(_))
                && matches!(self.runner.ceiling(lane), Ok(Hourly::Limit(_)))
                && row.engines().iter().any(|e| e.harness == "claude-print")
            {
                accounts.extend(Account::listed("claude-print", self.runner.profiles(lane)).0);
            }
        }
        if let Some(table) = &self.runner.adjudicate {
            for (name, harness, profiles) in table.kits(&self.runner.run) {
                if same(name, epoch.as_str()) && harness == "claude-print" {
                    accounts.extend(Account::listed(harness, profiles).0);
                }
            }
        }
        accounts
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
        let accounts = runner.account_entries(&table).map_err(invalid)?;
        let landings = runner.landings().map_err(invalid)?;
        Ok(Self {
            lanes: lanes.to_owned(),
            permissions: permissions::File::above(lanes),
            table,
            folders: Folders::beside(settings),
            landings,
            runner,
            origins,
            accounts,
        })
    }
}

struct PlannedLane<'a, 'c> {
    row: &'a types::LaneDemand,
    /// Every card that may start. A model lane passes over some as it fills its free slots.
    cards: Vec<&'a str>,
    room: usize,
    unknown_target: bool,
    ready: Ready<'c>,
    /// The cards to start, each with the index of its engine. Ship has none, and gives 0.
    starts: Vec<(&'a str, usize)>,
    /// The cards passed over, since every account of their engine is held.
    held: Vec<(&'a str, usize)>,
    /// What each of a model lane's engines starts on this pass.
    picked: Vec<Picked<'c>>,
    budget: Budget,
}

/// The account one engine of a lane starts on this pass.
#[derive(Clone)]
enum Picked<'c> {
    Unread,
    Start(Login<&'c str>),
    Held,
}

impl<'c> Picked<'c> {
    fn login(&self) -> Option<&Login<&'c str>> {
        match self {
            Self::Start(login) => Some(login),
            Self::Unread | Self::Held => None,
        }
    }
}

/// A model lane with cards left at the end of a pass's starts.
struct Waiting<'a, 'c> {
    lane: &'a str,
    engines: Vec<WaitingEngine<'c>>,
}

struct WaitingEngine<'c> {
    listed: Vec<Account<'c>>,
    picked: Option<Account<'c>>,
    /// A card of this engine was passed over.
    held: bool,
}

/// Every account the engines list, each once.
fn every_account<'c>(engines: &[WaitingEngine<'c>]) -> Vec<Account<'c>> {
    let mut accounts = Vec::new();
    for account in engines.iter().flat_map(|engine| &engine.listed) {
        if !accounts.contains(account) {
            accounts.push(*account);
        }
    }
    accounts
}

/// The gauges read this pass, each at most once, for the lanes and adjudication alike.
pub(super) type Gates<'c, 'o> = BTreeMap<Account<'c>, Gate<'o>>;

enum Pick<'c> {
    Start(Login<&'c str>),
    Held,
    Interrupted,
}

/// The loop was told to stop, or to start nothing more, while it planned.
struct Interrupted;

fn why<'c, 'g>(
    refusals: &Refusals,
    gates: &'g Gates<'c, '_>,
    account: Account<'c>,
) -> Option<Why<'g>> {
    let key = account.to_string();
    if refusals.logins.signed_out(&key) {
        return Some(Why::SignedOut);
    }
    let gate = gates.get(&account)?;
    if refusals.held(&key) {
        Some(Why::Refused)
    } else {
        gate.why()
    }
}

/// Why each listed account starts nothing, or none unless every one of them was read and is held.
fn all_held<'c, 'g>(
    refusals: &Refusals,
    gates: &'g Gates<'c, '_>,
    listed: &[Account<'c>],
) -> Option<Vec<(Account<'c>, Why<'g>)>> {
    listed
        .iter()
        .map(|&account| Some((account, why(refusals, gates, account)?)))
        .collect()
}

/// Every listed account's ceiling, or none unless every one of them is at one.
fn at_ceilings<'c>(gates: &Gates<'c, '_>, listed: &[Account<'c>]) -> Option<String> {
    let held: Option<Vec<_>> = listed
        .iter()
        .map(|account| {
            let held = gates.get(account)?.ceiling_hold()?;
            Some(format!("{account} {held}"))
        })
        .collect();
    held.map(|held| held.join("; "))
}

impl<'p> Pass<'p> {
    pub(super) fn standing(&self) -> bool {
        matches!(self.scope, Scope::Standing)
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

    fn refused(&mut self, account: Option<&str>) -> bool {
        let Some(account) = account else { return false };
        match self.refusals.refresh() {
            Ok(()) => self.refusals.held(account),
            Err(error) => {
                tracing::info!(account, "cm run: cannot check account refusals: {error}");
                true
            }
        }
    }

    /// Only Claude has multiple logins. Record a change only after a worker
    /// actually launches, including sessions started by the adjudicator.
    fn started_on(&mut self, login: &Login<&str>, listed: &[Login<&str>], gates: &Gates<'_, '_>) {
        let account = login.account();
        if let Some(message) =
            self.refusals
                .logins
                .switch(account, listed.iter().map(|l| l.account()), |old| {
                    why(self.refusals, gates, old)
                        .map(|why| why.to_string())
                        .or_else(|| {
                            gates
                                .get(&old)?
                                .needs_push()
                                .then(|| "needs push_through".to_owned())
                        })
                })
        {
            tracing::info!("cm run: {message}");
        }
        self.refusals.logins.started(account);
    }

    /// The account new work starts on, by [`gauge::next`]. Reads a gauge only when no
    /// earlier account has room, even one its vendor refused: a reading can end a refusal.
    async fn pick<'c, 'o>(
        &mut self,
        listed: &[Login<&'c str>],
        entries: &'o AccountEntries,
        gates: &mut Gates<'c, 'o>,
    ) -> Pick<'c> {
        let mut seen = Vec::new();
        loop {
            let login = match gauge::next(listed, &seen) {
                Next::Read(login) => login,
                Next::Start(login) => return Pick::Start(login.clone()),
                Next::Held => return Pick::Held,
            };
            let account = login.account();
            let key = account.to_string();
            if self.refusals.logins.signed_out(&key) {
                seen.push(Allows::Nothing);
                continue;
            }
            let gate = match gates.entry(account) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    if self.halted().await {
                        return Pick::Interrupted;
                    }
                    let Some((gate, windows, probe)) = Gate::read(
                        account,
                        login.dir(),
                        entries.reserve(&key),
                        entries.gauge_override.get(&key),
                        self.notices,
                        self.interrupt.wait(Duration::ZERO),
                    )
                    .await
                    else {
                        return Pick::Interrupted;
                    };
                    self.refusals.logins.observe(account, &probe);
                    self.refusals.observe(account, windows);
                    entry.insert(gate)
                }
            };
            // Asked even of a refused account: a gauge at its ceiling is what ends a named
            // run's wait.
            let until = entries.push_through.get(&key);
            let allows = gate
                .permission(account, until, OffsetDateTime::now_utc())
                .into();
            seen.push(if self.refused(Some(&key)) {
                Allows::Nothing
            } else {
                allows
            });
        }
    }

    /// Picks one engine's account, unless this pass already has.
    async fn pick_engine<'c, 'o>(
        &mut self,
        picked: &mut Picked<'c>,
        engine: &Engine<&'c str>,
        entries: &'o AccountEntries,
        gates: &mut Gates<'c, 'o>,
    ) -> Result<(), Interrupted> {
        if matches!(picked, Picked::Unread) {
            *picked = match self.pick(&engine.logins, entries, gates).await {
                Pick::Start(login) => Picked::Start(login),
                Pick::Held => Picked::Held,
                Pick::Interrupted => return Err(Interrupted),
            };
        }
        Ok(())
    }

    /// Puts each card on its engine, in the lane's order, until the free slots are full. A
    /// card whose engine's accounts are all held takes no slot, nor does a merge that a change
    /// about to land would undo. Cards are read only on a lane of several engines, and only
    /// while one of those can start something. One that can't be read waits for the next pass.
    async fn assign<'c, 'o>(
        &mut self,
        epoch: &Id,
        plan: &mut PlannedLane<'_, 'c>,
        entries: &'o AccountEntries,
        gates: &mut Gates<'c, 'o>,
        landing: &mut step_over::Landing<'_>,
    ) -> Result<(), Interrupted> {
        let Ready::Model(model) = &plan.ready else {
            plan.starts = plan.cards.iter().map(|&card| (card, 0)).collect();
            return Ok(());
        };
        let lane = plan.row.lane.as_str();
        plan.picked = vec![Picked::Unread; model.engines.len()];
        for &card in &plan.cards {
            if plan.starts.len() == plan.room {
                break;
            }
            let mut index = 0;
            if model.engines.len() > 1 {
                let mut open = false;
                for (picked, engine) in plan.picked.iter_mut().zip(&model.engines) {
                    self.pick_engine(picked, engine, entries, gates).await?;
                    if picked.login().is_some() {
                        open = true;
                        break;
                    }
                }
                if !open {
                    break;
                }
                if self.halted().await {
                    return Err(Interrupted);
                }
                let read = tracing::info_span!("model", lane, card);
                match history::standing(epoch, card).instrument(read).await {
                    Ok(view) => index = model.engine_of(lane, &view),
                    Err(error) => {
                        tracing::info!(
                            lane,
                            card,
                            "cm run: cannot read the model {card} names, so it waits for the next pass: {error}"
                        );
                        continue;
                    }
                }
            }
            self.pick_engine(
                &mut plan.picked[index],
                &model.engines[index],
                entries,
                gates,
            )
            .await?;
            if plan.picked[index].login().is_none() {
                plan.held.push((card, index));
                continue;
            }
            if self.standing() && same(lane, MERGE) {
                if self.halted().await {
                    return Err(Interrupted);
                }
                if self.stepped_over.steps_over(card, landing) {
                    continue;
                }
            }
            plan.starts.push((card, index));
        }
        Ok(())
    }

    fn refresh_starts(&mut self, lane: &str) -> Starts {
        self.refresh_outcomes();
        self.setups.starts(self.history, lane, self.began)
    }

    pub(super) async fn work(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &[types::LaneDemand],
        events: &types::Events,
        demand: DemandTime,
        gates: &mut Gates<'p, 'p>,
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
        // Before a pass can return early. A named run does this too: it keeps the standing loop
        // from its passes.
        self.close_ended(epoch, &events.lineage, &history).await;
        if self.standing() && !lanes.iter().any(|lane| lane.capacity_left.is_some()) {
            self.notices.demand(lanes);
            return Ok(());
        }
        let board = async { call!(with(epoch, "read")?, get_board, epoch.as_str(), None) }.await;
        self.read(Read::Board, &board);
        if self.interrupted().await {
            return Ok(());
        }
        let mut faulted = Vec::new();
        let in_flight = if let Ok(board) = board {
            *self.ship_gates = Some(word::ship_gates(&board.cards));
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
            if let Scope::Named(family) = self.scope {
                let read = family.select(epoch, &events.lineage, &board.cards).await;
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
                    *self.scope = Scope::Finished;
                    return Ok(());
                }
            } else {
                self.idle(lanes, &board.cards, demand.received);
                if let Err((span, error)) = super::file_faults(ctx, epoch, &mut faulted).await {
                    span.in_scope(|| tracing::info!("cm run: faults: {error}"));
                }
            }
            if self.interrupt.draining() {
                return Ok(());
            }
            // A named run still needs to distinguish pending starts from work held by spend.
            if self.notices.spend_held() && (self.standing() || self.notices.spend_limit.is_none())
            {
                return Ok(());
            }
            let before = self.named_blocks.len();
            let in_flight = self
                .starts(
                    ctx,
                    epoch,
                    lanes,
                    (events, &board.cards, history, gates),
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
                    *self.scope = Scope::Finished;
                }
                return Ok(());
            }
            in_flight
        } else if !self.standing() {
            return Ok(());
        } else {
            // The board gates starts. Demand and events still suffice for stalls.
            super::pending_cards(
                lanes,
                &events.entries,
                demand,
                Some(self.history),
                self.targets,
            )
        };
        if self.halted().await {
            return Ok(());
        }
        // A worker may have finished during the pass, even if the board failed.
        // Reading its spend can wait on the network, so look for a stop again.
        if self.spend_held().await || self.halted().await {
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
            &in_flight,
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

    async fn spend_held(&mut self) -> bool {
        // Once a pass skips work, keep the exemption from stalls for that pass.
        if self.notices.spend_held() {
            return true;
        }
        if let Ok(config) = self.config {
            self.notices
                .refresh_spend(config.runner.run.spend_limit_usd)
                .await;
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

    async fn starts<'a>(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &'a [types::LaneDemand],
        (events, board, mut history, gates): (
            &types::Events,
            &[types::CardLine],
            history::History,
            &mut Gates<'p, 'p>,
        ),
        demand: DemandTime,
        faulted: &[LaneFault],
    ) -> BTreeSet<&'a str> {
        let mut in_flight = BTreeSet::new();
        let mut planned = Vec::new();
        for row in lanes.iter().filter(|row| row.capacity_left.is_some()) {
            let lane = row.lane.as_str();
            if !row.claimable.iter().any(|card| self.scope.includes(card)) {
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
                |card| self.scope.includes(card),
                |id| demand.stopped_before_claim(self.history.stopped(id)),
            );
            in_flight.extend(reserved);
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
            }
            let budget = history.budget(&events.entries, lane, demand, limit, self.history);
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
            if cards.is_empty() {
                let account = match &ready {
                    Ready::Model(model) => Some(
                        every_account(&model.waiting(&[], &[]))
                            .iter()
                            .map(Account::to_string)
                            .collect::<Vec<_>>()
                            .join(", "),
                    ),
                    Ready::Ship(_) => None,
                };
                if row.capacity_left == Some(0) {
                    tracing::debug!(lane, account, "no room");
                } else {
                    tracing::debug!(lane, account, pending, "starts already pending");
                }
            }
            planned.push(PlannedLane {
                row,
                cards,
                room,
                unknown_target,
                ready,
                starts: Vec::new(),
                held: Vec::new(),
                picked: Vec::new(),
                budget,
            });
        }
        let Ok(config) = self.config else {
            return in_flight;
        };
        let mut landing =
            step_over::Landing::new(epoch, config, board, &events.entries, demand.received);
        for plan in &mut planned {
            let assigned = self
                .assign(epoch, plan, &config.accounts, gates, &mut landing)
                .await;
            if let Err(Interrupted) = assigned {
                return in_flight;
            }
        }

        let mut waiting = Vec::new();
        'lanes: for mut plan in planned {
            let lane = plan.row.lane.as_str();
            let ready = &plan.ready;
            for &(card, index) in &plan.starts {
                let login = plan.picked.get(index).and_then(Picked::login);
                let worker = match (ready, login) {
                    (Ready::Ship(ship), _) => Worker::Ship(ship),
                    (Ready::Model(model), Some(login)) => {
                        Worker::Model(model, &model.engines[index], login)
                    }
                    (Ready::Model(_), None) => continue,
                };
                let mut meter = login.and_then(|login| {
                    let account = login.account();
                    let until = config.accounts.push_through.get(&account.to_string());
                    Some((account, gates.get_mut(&account)?, until))
                });
                let account_name = meter.as_ref().map(|(account, _, _)| account.to_string());
                if plan.budget.slots() == 0 {
                    if let Some((limit, release)) = plan.budget.hold() {
                        self.notices.ceiling(lane, limit, release);
                    }
                    continue 'lanes;
                }
                if meter
                    .as_ref()
                    .is_some_and(|(_, gauge, _)| gauge.hold().is_some())
                {
                    // The lane's other cards may be on another account.
                    continue;
                }
                if self.halted().await {
                    return in_flight;
                }
                let mut setup = self.refresh_starts(lane);
                if matches!(setup, Starts::Hold) {
                    break;
                }
                if self.refused(account_name.as_deref()) {
                    continue;
                }
                let launch = match Id::random() {
                    Ok(launch) => launch,
                    Err(error) => {
                        tracing::info!(
                            lane,
                            card,
                            account = account_name.as_deref(),
                            "cm run: starts: {lane}: no launch randomness: {error}"
                        );
                        break;
                    }
                };
                let mut permission = |now| match &mut meter {
                    Some((account, gauge, until)) => gauge.permission(*account, *until, now),
                    None => Permission::Start,
                };
                if matches!(permission(OffsetDateTime::now_utc()), Permission::Hold) {
                    continue;
                }
                let mut pushed_through = None;
                let trace = telemetry::Reserved::new();
                let start = tracing::info_span!("start", lane, card, %launch, account = account_name.as_deref());
                let started = async {
                    History::save_target(ready.logs(), &launch, card)?;
                    let authorize = async || {
                        // The spend read can wait on the network. A stop or another worker's
                        // refusal can arrive meanwhile, so nothing after it may wait.
                        if self.spend_held().await || self.halted().await {
                            return None;
                        }
                        setup = self.refresh_starts(lane);
                        if matches!(setup, Starts::Hold) || self.refused(account_name.as_deref()) {
                            return None;
                        }
                        let now = OffsetDateTime::now_utc();
                        let at = now.unix_timestamp().max(0) as u64;
                        match permission(now) {
                            Permission::Start | Permission::Override(_) => Some(at),
                            Permission::PushThrough(until) => {
                                pushed_through = Some(until);
                                Some(at)
                            }
                            Permission::Hold => None,
                        }
                    };
                    let mut reserved_at = None;
                    let reserve = |at| reserved_at = Some(at);
                    let confirmed = trace
                        .scope(confirm_start(
                            epoch, lane, &launch, reserve, authorize, &start,
                        ))
                        .await;
                    if let Some(at) = reserved_at {
                        plan.budget.reserve(at);
                        self.targets.remember(&launch, lane, card, at);
                    }
                    if !confirmed? {
                        return Ok(None);
                    }
                    let _start = start.enter();
                    self.targets.confirm(&launch);
                    in_flight.insert(card);
                    self.history.confirm(lane, &launch, ready.logs(), card);
                    let _timing = telemetry::Start::finished(&trace).attach();
                    launch_worker(
                        ctx,
                        (epoch, self.cm),
                        (lane, card),
                        worker,
                        (&launch, self.refusals),
                        (&events.entries, self.history),
                    )
                    .map(Some)
                }
                .await;
                let _start = start.enter();
                if let (Some((account, gauge, _)), Some(until)) = (&mut meter, pushed_through) {
                    gauge.announce(*account, until);
                }
                match started {
                    Ok(None) => break,
                    Ok(Some(())) => {
                        if let (Ready::Model(model), Some(login)) = (ready, login) {
                            self.started_on(login, &model.engines[index].logins, gates);
                        }
                        self.notices.started(lane);
                        if matches!(setup, Starts::Retry) {
                            break;
                        }
                    }
                    Err(error) => {
                        tracing::info!(
                            "cm run: starts: {lane} launch={launch} card={card}: {error}"
                        );
                    }
                }
            }
            if let Ready::Model(model) = ready
                && plan
                    .row
                    .claimable
                    .iter()
                    .any(|card| !in_flight.contains(card.as_str()))
            {
                let engines = model.waiting(&plan.picked, &plan.held);
                if !self.standing() && !plan.unknown_target && !plan.cards.is_empty() {
                    if let Some(detail) = at_ceilings(gates, &every_account(&engines)) {
                        self.block_named(plan.row, format!("held by {detail}"));
                    } else {
                        for (index, engine) in engines.iter().enumerate() {
                            let Some(detail) = at_ceilings(gates, &engine.listed) else {
                                continue;
                            };
                            let cards = plan.held.iter().filter(|(_, at)| *at == index);
                            self.block_cards(
                                lane,
                                cards.map(|(card, _)| *card),
                                format!("held by {detail}"),
                            );
                        }
                    }
                }
                waiting.push(Waiting { lane, engines });
            }
        }
        // A later lane may be the first to encounter an account's gauge hold.
        for Waiting { lane, mut engines } in waiting {
            let picked: Vec<_> = engines.iter().filter_map(|engine| engine.picked).collect();
            let held = all_held(self.refusals, gates, &every_account(&engines)).or_else(|| {
                // Another engine can start, but a card waits for one that can't.
                engines.retain(|engine| engine.held);
                all_held(self.refusals, gates, &every_account(&engines))
                    .filter(|held| !held.is_empty())
            });
            if let Some(held) = held {
                self.account_holds.insert(lane.to_owned());
                self.notices.accounts_hold(lane, &held);
            } else if picked
                .into_iter()
                .any(|account| why(self.refusals, gates, account).is_some())
            {
                // Its account ran out part-way through the pass. The next one picks again.
                self.account_holds.insert(lane.to_owned());
            }
        }
        in_flight
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    run: RunSettings,
    #[serde(default)]
    operator: BTreeMap<String, super::operator::Settings>,
    #[serde(default)]
    harnesses: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    prices: BTreeMap<String, Price>,
    #[serde(default)]
    lanes: BTreeMap<String, Lane>,
    #[serde(default)]
    push_through: Vec<toml::Value>,
    #[serde(default)]
    gauge_override: Vec<toml::Value>,
    #[serde(default)]
    reserve: BTreeMap<String, toml::Value>,
    adjudicate: Option<adjudicate::Table>,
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
    /// The profiles every Claude lane and the adjudicator may start on, first choice first.
    profiles: Option<Vec<String>>,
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
                "`profiles` under [run] lists the logins of every Claude lane and the adjudication reader, and one that differs has its own `profiles`. Replace these lines",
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

    /// The profiles a Claude lane may start on: its own, or every lane's.
    fn profiles(&self, lane: &str) -> Option<&[String]> {
        self.lane(lane)
            .and_then(|lane| lane.profiles.as_deref())
            .or(self.run.profiles.as_deref())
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

    fn account_entries(&self, table: &crate::lanes::Lanes) -> Result<AccountEntries, Error> {
        if self.push_through.is_empty() && self.gauge_override.is_empty() && self.reserve.is_empty()
        {
            return Ok(AccountEntries::default());
        }
        let mut accounts = BTreeSet::new();
        let mut unassigned = Vec::new();
        for row in &table.body.lanes {
            let lane = &row.head().name;
            let engines = row.engines();
            let harnesses: BTreeSet<_> = engines.iter().map(|e| e.harness.as_str()).collect();
            for harness in harnesses {
                let (named, problems) = Account::listed(harness, self.profiles(lane));
                accounts.extend(named.iter().map(Account::to_string));
                unassigned.extend(problems.iter().map(|error| format!("{lane}: {error}")));
            }
        }
        let kits = (self.adjudicate.iter()).flat_map(|table| table.kits(&self.run));
        for (epoch, harness, profiles) in kits {
            let (named, problems) = Account::listed(harness, profiles);
            accounts.extend(named.iter().map(Account::to_string));
            unassigned.extend(
                problems
                    .iter()
                    .map(|error| format!("adjudicate.epochs.{epoch}: {error}")),
            );
        }
        accounts.extend(
            self.operator
                .values()
                .flat_map(|op| op.accounts())
                .map(|(_, account)| account.to_owned()),
        );
        self.read_account_entries(|name| {
            if accounts.contains(name) {
                Ok(())
            } else {
                Err(format!("no lane in the lane table has account {name:?}"))
            }
        })
        .map_err(|mut problems| {
            // Refusing the settings skips Ready, which normally explains these lane errors.
            problems.extend(unassigned);
            Error::Input(problems.join(". "))
        })
    }

    fn read_account_entries(
        &self,
        check_account: impl Fn(&str) -> Result<(), String>,
    ) -> Result<AccountEntries, Vec<String>> {
        let push_through = read_entries(
            "push_through",
            &["account", "until"],
            &self.push_through,
            &check_account,
            |_, until, _| until,
        );
        // No weekly reset is further away, so a later end could outlast the owner's reading.
        let latest = OffsetDateTime::now_utc() + time::Duration::days(7);
        let gauge_override = read_entries(
            "gauge_override",
            &["account", "used", "until"],
            &self.gauge_override,
            &check_account,
            |fields, until, problem| {
                let used = match fields.get("used") {
                    Some(value) => {
                        let used = percentage(value);
                        if used.is_none() {
                            problem(format!("used {value} must be a number from 0 to 100"));
                        }
                        used
                    }
                    None => {
                        problem("used is required and must be a number from 0 to 100".to_owned());
                        None
                    }
                };
                if let Some(until) = until.as_ref().filter(|until| until.is_after(latest)) {
                    problem(format!(
                        "until {until} is more than seven days away, past the next weekly reset"
                    ));
                }
                Some(Override {
                    used: used?,
                    until: until?,
                })
            },
        );
        let mut problems = Vec::new();
        let mut reserves = BTreeMap::new();
        for (name, value) in &self.reserve {
            let label = format!("reserve {name:?}");
            if let Err(reason) = check_account(name) {
                problems.push(format!("{label}: {reason}"));
            }
            let Some(fields) = value.as_table() else {
                problems.push(format!(
                    "{label}: expected a table with five_hour or weekly"
                ));
                continue;
            };
            let mut reserve = Reserve::default();
            for (key, value) in fields {
                match (key.as_str(), percentage(value)) {
                    ("five_hour", Some(percent)) => reserve.five_hour = percent,
                    ("weekly", Some(percent)) => reserve.weekly = Some(percent),
                    ("five_hour" | "weekly", None) => problems.push(format!(
                        "{label}: {key} {value} must be a number from 0 to 100"
                    )),
                    _ => problems.push(format!("{label}: unknown key {key:?}")),
                }
            }
            reserves.insert(name.clone(), reserve);
        }
        match (push_through, gauge_override) {
            (Ok(push_through), Ok(gauge_override)) if problems.is_empty() => Ok(AccountEntries {
                push_through,
                gauge_override,
                reserves,
            }),
            (push_through, gauge_override) => Err([push_through.err(), gauge_override.err()]
                .into_iter()
                .flatten()
                .flatten()
                .chain(problems)
                .collect()),
        }
    }
}

/// How many starts that come to nothing a lane may have in an hour.
enum Hourly {
    Limit(NonZeroUsize),
    /// The settings give the lane a ceiling of 0. Holds what to say of it.
    Paused(String),
}

/// What the settings file says of each account's gauge.
#[derive(Default)]
struct AccountEntries {
    push_through: BTreeMap<String, ResetTime>,
    gauge_override: BTreeMap<String, Override>,
    reserves: BTreeMap<String, Reserve>,
}

impl AccountEntries {
    fn reserve(&self, name: &str) -> Reserve {
        self.reserves.get(name).copied().unwrap_or_default()
    }
}

fn percentage(value: &toml::Value) -> Option<f64> {
    value
        .as_float()
        .or_else(|| value.as_integer().map(|used| used as f64))
        .filter(|used| (0.0..=100.0).contains(used))
}

/// The `setting` list's entries by account, or every problem in it. Each entry is a table of
/// `keys`, and `read` takes what it holds beyond the account and the end time.
fn read_entries<T>(
    setting: &str,
    keys: &[&str],
    entries: &[toml::Value],
    check_account: impl Fn(&str) -> Result<(), String>,
    read: impl Fn(&toml::Table, Option<ResetTime>, &mut dyn FnMut(String)) -> Option<T>,
) -> Result<BTreeMap<String, T>, Vec<String>> {
    let mut accounts = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut problems = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let label = format!("{setting} entry {}", index + 1);
        let Some(fields) = entry.as_table() else {
            problems.push(format!(
                "{label} {entry}: expected a table with {}",
                keys.join(" and ")
            ));
            continue;
        };
        let name = fields.get("account").and_then(toml::Value::as_str);
        let label = match name {
            Some(name) => format!("{label} ({name:?})"),
            None => label,
        };
        let mut problem = |why| problems.push(format!("{label}: {why}"));
        for field in fields.keys().filter(|key| !keys.contains(&key.as_str())) {
            problem(format!("unknown key {field:?}"));
        }
        match name {
            Some(name) => {
                if let Err(reason) = check_account(name) {
                    problem(reason);
                }
                if !seen.insert(name) {
                    problem(format!("account {name:?} is named twice"));
                }
            }
            None => problem("account is required and must be a string".to_owned()),
        }
        let until = match fields.get("until").and_then(toml::Value::as_str) {
            Some(value) => match ResetTime::parse(value) {
                Ok(until) => Some(until),
                Err(error) => {
                    problem(format!("until {value:?} must be an RFC 3339 time: {error}"));
                    None
                }
            },
            None => {
                problem("until is required and must be an RFC 3339 time string".to_owned());
                None
            }
        };
        let value = read(fields, until, &mut problem);
        if let (Some(name), Some(value)) = (name, value) {
            accounts.insert(name.to_owned(), value);
        }
    }
    if problems.is_empty() {
        Ok(accounts)
    } else {
        Err(problems)
    }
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
    /// The profiles this Claude lane may start on, in place of `[run]`'s.
    profiles: Option<Vec<String>>,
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

pub(super) fn operators(path: &Path) -> Result<BTreeMap<String, super::operator::Settings>, Error> {
    Ok(read_settings(path)?.operator)
}

pub(super) fn operator_reserve(path: &Path, account: &str) -> Result<Reserve, Error> {
    Ok(read_settings(path)?.overrides(path)?.reserve(account))
}

fn read_settings(path: &Path) -> Result<Settings, Error> {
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
    if !problems.is_empty() {
        // Callers cannot validate their account entries after this refusal.
        if let Err(entries) = settings.named_account_entries() {
            problems.extend(entries);
        }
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

// Loop plans borrow the name from the pass. A manual plan outlives its settings.
#[derive(Clone)]
struct Profile<T> {
    name: T,
    path: PathBuf,
}

impl<T> Profile<T> {
    fn read<'a>(name: &'a str) -> Result<Self, Error>
    where
        T: From<&'a str>,
    {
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
enum Login<T> {
    Codex,
    Claude(Profile<T>),
}

impl<T> Login<T> {
    fn read<'a>(account: Account<'a>) -> Result<Self, Error>
    where
        T: From<&'a str>,
    {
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

impl<'a> Login<&'a str> {
    fn account(&self) -> Account<'a> {
        match self {
            Self::Codex => Account::Codex,
            Self::Claude(profile) => Account::Claude(profile.name),
        }
    }
}

impl Login<String> {
    fn account(&self) -> Account<'_> {
        match self {
            Self::Codex => Account::Codex,
            Self::Claude(profile) => Account::Claude(&profile.name),
        }
    }
}

/// The accounts a lane or kit lists, in order, or every problem with them.
fn logins<'a, T: From<&'a str>>(
    harness: &str,
    profiles: Option<&'a [String]>,
) -> Result<Vec<Login<T>>, Vec<String>> {
    let (accounts, problems) = Account::listed(harness, profiles);
    let mut problems: Vec<_> = problems.iter().map(ToString::to_string).collect();
    let mut logins = Vec::new();
    for account in accounts {
        match Login::read(account) {
            Ok(login) => logins.push(login),
            Err(error) => problems.push(error.to_string()),
        }
    }
    if problems.is_empty() {
        Ok(logins)
    } else {
        Err(problems)
    }
}

// A supplied command and cm usage can both name an account outside the lane table.
fn account_overrides(settings: Option<&Path>) -> Result<AccountEntries, Error> {
    let Some(path) = settings else {
        return Ok(AccountEntries::default());
    };
    read_settings(path)?.overrides(path)
}

impl Settings {
    // Without the loop's full lane table, validate the names directly.
    fn named_account_entries(&self) -> Result<AccountEntries, Vec<String>> {
        self.read_account_entries(|key| Account::parse(key).map(|_| ()).map_err(|e| e.to_string()))
    }

    fn overrides(&self, path: &Path) -> Result<AccountEntries, Error> {
        self.named_account_entries().map_err(|problems| {
            Error::Input(format!("{}: {}", path.display(), problems.join(". ")))
        })
    }
}

/// A standalone check has no lane table. Only the requested profile needs to exist locally.
pub(crate) fn usage(ctx: &Ctx, name: &str, settings: Option<&Path>) -> Result<(), Error> {
    let account = Account::parse(name).map_err(|error| Error::Input(error.to_string()))?;
    let entries = account_overrides(settings)?;
    let logins = [Login::<String>::read(account)?];
    let (_, reason) = WorkerGate::open(&logins, &entries).usage()?;
    ctx.show(
        &serde_json::json!({"account": name, "may_start": true, "reason": reason}),
        || format!("{account} may start ({reason})"),
    )
}

pub(crate) struct ReviewPlan {
    pub(crate) kit: Kit,
    pub(crate) command: Line,
    pub(crate) account: String,
    pub(crate) profile: Option<PathBuf>,
    pub(crate) origin: String,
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
    use_reserves: bool,
) -> Result<ReviewPlan, Error> {
    let table = read_lanes(lanes)?;
    let row =
        model_row(&table, lane.as_str()).ok_or_else(|| Error::UnknownWorkerLane(lane.clone()))?;
    let runner = read_settings(settings)?;
    let kit = &row.kit;
    let permissions = permissions::File::above(lanes);
    let command = runner.command(&kit.harness, &kit.model, &kit.effort, &permissions);
    let logins = logins::<String>(&kit.harness, runner.profiles(lane.as_str()));
    let entries = runner.overrides(settings);
    let origins = runner.origins();
    match (command, logins, entries, origins) {
        (Ok(command), Ok(logins), Ok(mut entries), Ok(origins)) => {
            if !use_reserves {
                entries.reserves.clear();
            }
            let (login, reason) = WorkerGate::open(&logins, &entries).usage()?;
            let account = login.account();
            eprintln!("cm review: {account} may start ({reason})");
            Ok(ReviewPlan {
                kit: runner.kit(&kit.harness, &kit.model, &kit.effort),
                command,
                account: account.to_string(),
                profile: login.dir().map(Path::to_owned),
                origin: origins.of(repo),
            })
        }
        (command, logins, entries, origins) => {
            let mut problems = Vec::new();
            problems.extend(command.err().map(|e| e.to_string()));
            problems.extend(logins.err().into_iter().flatten());
            problems.extend(entries.err().map(|e| e.to_string()));
            problems.extend(origins.err().map(|e| e.to_string()));
            Err(Error::WorkerSettings {
                lane: lane.clone(),
                problems,
            })
        }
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
        logins: Vec<Login<String>>,
        entries: AccountEntries,
        /// Set as the gauges are read, just before the first request.
        picked: OnceCell<Choice>,
    },
}

struct Choice {
    login: Login<String>,
    switch: Option<String>,
}

fn command_profile() -> Result<Profile<String>, Error> {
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
        let (login, entries) = match (login, account_overrides(settings)) {
            (Ok(login), Ok(entries)) => (login, entries),
            (Err(profile), Err(settings)) => {
                return Err(Error::Input(format!("{profile}. {settings}")));
            }
            (Err(error), _) | (_, Err(error)) => return Err(error),
        };
        self.start = ManualStart::Metered {
            logins: vec![login],
            entries,
            picked: OnceCell::new(),
        };
        Ok(())
    }

    /// The account picked, or the first choice until one is.
    fn login(&self) -> Option<&Login<String>> {
        match &self.start {
            ManualStart::Metered { logins, picked, .. } => picked
                .get()
                .map(|choice| &choice.login)
                .or_else(|| logins.first()),
            ManualStart::Unmetered => None,
        }
    }

    pub(crate) fn configured_account(&self) -> Option<String> {
        self.login().map(|login| login.account().to_string())
    }

    pub(crate) fn profile_dir(&self) -> Option<&Path> {
        self.login().and_then(Login::dir)
    }

    /// Reads the gauges and picks the account this plan's worker runs on.
    pub(crate) fn start_gate(&self, history: &mut Logins) -> Option<WorkerGate<'_>> {
        let ManualStart::Metered {
            logins,
            entries,
            picked,
        } = &self.start
        else {
            return None;
        };
        let gate = WorkerGate::with_history(logins, entries, history);
        if let Some(login) = gate.login() {
            picked.get_or_init(|| Choice {
                login: login.clone(),
                switch: history.switch(
                    login.account(),
                    logins.iter().map(|l| l.account()),
                    |old| {
                        let held = gate.held.iter().find(|m| m.account == old)?;
                        Some(
                            held.gate.why().map_or_else(
                                || "needs push_through".to_owned(),
                                |why| why.to_string(),
                            ),
                        )
                    },
                ),
            });
        }
        Some(gate)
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

/// One manual start's accounts, read as far down the list as the choice needed.
pub(crate) struct WorkerGate<'a> {
    picked: Option<(&'a Login<String>, Metered<'a>)>,
    /// The others read.
    held: Vec<Metered<'a>>,
    /// Already announced on a previous turn. No gauge was read.
    still_out: Vec<Account<'a>>,
}

struct Metered<'a> {
    account: Account<'a>,
    until: Option<&'a ResetTime>,
    gate: Gate<'a>,
}

impl<'a> Metered<'a> {
    fn permission(&mut self) -> Permission<'a, 'a> {
        self.gate
            .permission(self.account, self.until, OffsetDateTime::now_utc())
    }
}

/// What to tell the operator about an authorized request.
pub(crate) type Announce<'a> = Box<dyn FnOnce() + 'a>;

impl<'a> WorkerGate<'a> {
    fn open(logins: &'a [Login<String>], entries: &'a AccountEntries) -> Self {
        Self::with_history(logins, entries, &mut Logins::default())
    }

    fn with_history(
        logins: &'a [Login<String>],
        entries: &'a AccountEntries,
        history: &mut Logins,
    ) -> Self {
        let mut still_out = Vec::new();
        for login in logins {
            let account = login.account();
            if history.signed_out(&account.to_string()) {
                history.observe(account, &Probe::ask(login.dir()));
                if history.signed_out(&account.to_string()) {
                    still_out.push(account);
                }
            }
        }
        let mut held = Vec::<Metered<'a>>::new();
        let mut seen = Vec::new();
        let picked = loop {
            let login = match gauge::next(logins, &seen) {
                Next::Read(login) => login,
                Next::Start(login) => break Some(login),
                Next::Held => break None,
            };
            let account = login.account();
            if still_out.contains(&account) {
                seen.push(Allows::Nothing);
                continue;
            }
            let key = account.to_string();
            let mut metered = Metered {
                account,
                until: entries.push_through.get(&key),
                gate: Gate::manual(
                    history,
                    account,
                    login.dir(),
                    entries.reserve(&key),
                    entries.gauge_override.get(&key),
                ),
            };
            seen.push(metered.permission().into());
            held.push(metered);
        };
        let picked = picked.and_then(|login| {
            let at = held.iter().position(|m| m.account == login.account())?;
            Some((login, held.remove(at)))
        });
        if picked.is_some() {
            for skipped in held.iter().filter(|m| m.gate.signed_out()) {
                eprintln!("cm: {} {}", skipped.account, skipped.account.signed_out());
            }
        }
        Self {
            picked,
            held,
            still_out,
        }
    }

    fn login(&self) -> Option<&'a Login<String>> {
        self.picked.as_ref().map(|(login, _)| *login)
    }

    /// The account to start on and why it may start, for a check no request follows.
    fn usage(mut self) -> Result<(&'a Login<String>, String), Error> {
        if let Some((login, mut metered)) = self.picked.take() {
            match metered.permission() {
                Permission::Start => return Ok((login, "below all applicable ceilings".into())),
                Permission::Override(owner) => {
                    return Ok((login, format!("gauge override {owner}")));
                }
                Permission::PushThrough(until) => {
                    return Ok((login, format!("push_through until {until}")));
                }
                Permission::Hold => self.held.push(metered),
            }
        }
        Err(Error::UsageHeld(
            self.holds()
                .map(|(account, held)| {
                    let why = match held {
                        Why::SignedOut => account.signed_out(),
                        Why::Gauge(held) => held.detail.clone(),
                        Why::Refused => held.to_string(),
                    };
                    (account.to_string(), why)
                })
                .collect(),
        ))
    }

    fn holds(&self) -> impl Iterator<Item = (Account<'a>, Why<'_>)> {
        self.held
            .iter()
            .filter_map(|m| Some((m.account, m.gate.why()?)))
    }

    fn refusal(&self, lane: &Id) -> Error {
        let mut reasons: Vec<_> = self
            .still_out
            .iter()
            .map(|account| format!("{account} remains signed out"))
            .collect();
        for (account, held) in self.holds() {
            match held {
                Why::SignedOut => reasons.push(format!("{account} {}", account.signed_out())),
                Why::Refused => reasons.push(format!("{account} {held}")),
                Why::Gauge(held) => {
                    eprintln!("cm work: {account} held ({}), lane {lane}", held.detail);
                    reasons.push(format!("{account} is held by the {} gauge", held.window));
                }
            }
        }
        Error::WorkerStartHeld {
            lane: lane.clone(),
            reason: reasons.join(", "),
        }
    }

    /// Terminal output can block past the end of the authorization, so nothing is printed for an
    /// allowed request here. The caller sends it, then runs the announcement.
    pub(crate) fn authorize(mut self, lane: &'a Id) -> Result<Option<Announce<'a>>, Error> {
        let Some((_, mut metered)) = self.picked.take() else {
            return Err(self.refusal(lane));
        };
        let account = metered.account;
        match metered.permission() {
            Permission::Start => Ok(None),
            Permission::Override(owner) => Ok(Some(Box::new(move || {
                eprintln!(
                    "cm work: {account} {} gauge unread, gauge_override {owner} stands in, lane {lane}",
                    metered.gate.unread_window()
                );
            }))),
            Permission::PushThrough(until) => Ok(Some(Box::new(move || {
                metered.gate.announce(account, until);
            }))),
            Permission::Hold => {
                self.held.push(metered);
                Err(self.refusal(lane))
            }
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
    use_reserves: bool,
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
            engines::<String>(runner.as_ref(), lane.as_str(), &rows, &permissions)
                .map(|engines| engines.into_iter().nth(engine))
        }
        false => Ok(None),
    };
    let accounts = match runner.as_ref().zip(settings) {
        Some((runner, path)) if configured => runner
            .account_entries(table)
            .map_err(|error| format!("{}: {error}", path.display())),
        _ => Ok(AccountEntries::default()),
    };
    match (dir, origins, chosen, accounts) {
        (Ok(dir), Ok(origins), Ok(chosen), Ok(mut entries)) => {
            if !use_reserves {
                entries.reserves.clear();
            }
            let (command, kit, also, start) = match chosen {
                Some(engine) => (
                    engine.command,
                    Some(engine.kit),
                    engine.also,
                    ManualStart::Metered {
                        logins: engine.logins,
                        entries,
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
        (dir, origins, chosen, accounts) => {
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
                .chain(accounts.err())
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

impl Ready<'_> {
    fn logs(&self) -> &Path {
        match self {
            Self::Model(model) => &model.logs,
            Self::Ship(ship) => &ship.logs,
        }
    }
}

/// What one start launches: an engine's worker on the account picked for it, or ship's.
#[derive(Clone, Copy)]
enum Worker<'a> {
    Model(&'a Model<'a>, &'a Engine<&'a str>, &'a Login<&'a str>),
    Ship(&'a Ship<'a>),
}

struct Model<'a> {
    origins: &'a Origins,
    lanes: &'a Path,
    worktrees: PathBuf,
    /// Where a retried card's earlier attempt can be.
    attempt_roots: Vec<PathBuf>,
    logs: PathBuf,
    /// The lane's first engine, then those in `also`.
    engines: Vec<Engine<&'a str>>,
    direct: bool,
}

/// One engine of a lane, with what starting a worker on it needs.
struct Engine<T> {
    kit: Kit,
    /// One of the lane's `also` engines, not its first.
    also: bool,
    command: Line,
    logins: Vec<Login<T>>,
}

/// Why some of a lane's engines can't start, each said once.
#[derive(Default)]
struct EngineProblems {
    commands: Vec<String>,
    accounts: Vec<String>,
}

/// Each engine of a lane, ready to start, or what is wrong with any that can't.
fn engines<'a, T: From<&'a str>>(
    settings: Option<&'a Settings>,
    lane: &str,
    rows: &[types::EngineRow],
    permissions: &Result<permissions::File, Error>,
) -> Result<Vec<Engine<T>>, EngineProblems> {
    let profiles = settings.and_then(|settings| settings.profiles(lane));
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
        match (command, logins(harness, profiles)) {
            (Ok((kit, command)), Ok(logins)) => engines.push(Engine {
                kit,
                also: index > 0,
                command,
                logins,
            }),
            (command, logins) => {
                if let Err(why) = command {
                    once(&mut problems.commands, why.to_string());
                }
                for problem in logins.err().into_iter().flatten() {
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
        let engines = engines(Some(settings), lane, &rows, &config.permissions);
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

    fn engine_of(&self, lane: &str, view: &types::CardView) -> usize {
        let models = self.engines.iter().map(|engine| engine.kit.model.as_str());
        lanes::engine_of(models, lane, view)
    }

    /// Each engine's accounts, what this pass picked for it and whether a card waits for it.
    fn waiting(&self, picked: &[Picked<'a>], held: &[(&str, usize)]) -> Vec<WaitingEngine<'a>> {
        let engines = self.engines.iter().enumerate();
        engines
            .map(|(index, engine)| WaitingEngine {
                listed: engine.logins.iter().map(|login| login.account()).collect(),
                picked: picked
                    .get(index)
                    .and_then(Picked::login)
                    .map(|login| login.account()),
                held: held.iter().any(|(_, at)| *at == index),
            })
            .collect()
    }

    fn spawn(
        &self,
        (epoch, cm): (&Id, &Path),
        (lane, card): (&str, &str),
        (launch, engine, login, watch): (&Id, &Engine<&str>, &Login<&str>, Watch),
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

async fn confirm_start(
    epoch: &Id,
    lane: &str,
    launch: &Id,
    reserve: impl FnOnce(u64),
    authorize: impl AsyncFnOnce() -> Option<u64>,
    start: &tracing::Span,
) -> Result<bool, Error> {
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let mut sent_at = None;
    let mut retried = false;
    let mut authorize = Some(async || {
        sent_at = authorize().await;
        sent_at.is_some()
    });
    let attempt = || {
        let run = with(epoch, "run")?;
        let body = &body;
        let authorize = authorize.take();
        Ok(async move {
            // Recheck setup, spend and the gauge after client setup, just before
            // the first send. A later failure holds the next start while this
            // launch keeps its retries.
            if let Some(authorize) = authorize
                && !authorize().await
            {
                return Ok(None);
            }
            async { call!(run, record_start, epoch.as_str(), lane, body) }
                .instrument(start.clone())
                .await
                .map(Some)
        })
    };
    let reply = api::retrying(attempt, || retried = true, start).await;
    // A refusal on a retry cannot rule out an earlier write under this launch.
    if let Some(at) = sent_at
        && (retried
            || !matches!(
                &reply,
                Err(Error::Refused(_) | Error::Token(_) | Error::Upgrade { .. })
            ))
    {
        reserve(at);
    }
    let Some(started) = reply? else {
        return Ok(false);
    };
    if !same(&started.launch, launch.as_str()) || !same(&started.lane, lane) {
        return Err(Error::BadReply {
            operation: "record_start",
            why: format!(
                "confirmed launch {} on lane {}, expected {launch} on {lane}",
                started.launch, started.lane
            ),
        });
    }
    Ok(true)
}

fn launch_worker(
    ctx: &Ctx,
    (epoch, cm): (&Id, &Path),
    (lane, card): (&str, &str),
    worker: Worker<'_>,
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
        Worker::Model(model, engine, login) => (model, engine, login),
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
        Login::Claude(profile) => Some(profile.name),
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
            "line 2, column 12: invalid type, expected a sequence",
        );
    }

    #[test]
    fn every_retired_key_is_refused_in_one_message_whatever_it_holds() {
        assert_settings_error(
            "[lanes.build]\norigin = 'https://secret@example.invalid/r'\nworktrees = 5\nlogs = ''\nprofile = 98765\n[lanes.ship]\ncheckout = '/w'\nlogs = 'l'\n[adjudicate]\nlogs = []\nsessions = 's'\n[adjudicate.epochs.demo]\nharness = 'h'\nmodel = 'm'\neffort = 'e'\nprofile = 'p'",
            "cm clones a repository from the address its name makes, so a lane has no `origin` or `checkout`. Delete these lines: `origin` under [lanes.build], `checkout` under [lanes.ship]. \
             cm keeps a lane's clones in trees.noindex/<lane> and its logs in logs/<lane>, beside the settings file. Delete these lines: `worktrees` under [lanes.build], `logs` under [lanes.build], `logs` under [lanes.ship]. \
             cm keeps adjudication logs in adjudicate/logs and its sessions in adjudicate/sessions, beside the settings file. Delete these lines: `logs` under [adjudicate], `sessions` under [adjudicate]. \
             `profiles` under [run] lists the logins of every Claude lane and the adjudication reader, and one that differs has its own `profiles`. Replace these lines: `profile` under [lanes.build], `profile` under [adjudicate.epochs.demo]",
        );
        for (table, key, why) in [
            (
                "lanes.build",
                "origin",
                "so a lane has no `origin` or `checkout`. Delete",
            ),
            ("lanes.build", "worktrees", "in trees.noindex/<lane>"),
            ("adjudicate", "sessions", "in adjudicate/sessions"),
            ("lanes.build", "profile", "`profiles` under [run]"),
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
