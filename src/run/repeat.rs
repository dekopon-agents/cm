//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use time::OffsetDateTime;
use tokio::signal::unix::{Signal, SignalKind, signal};
use toml::Spanned;
use toml::de::{DeTable, DeValue, Deserializer};

use super::gauge::{Account, Gate, Permission, PushThrough, TimeError, Timestamp};
use super::history::{self, Budget};
use super::setup::{History, Lanes as SetupLanes, Launch, Starts, log_path};
use super::wait::{Notices, Read};
use super::{
    DEFAULT_CEILING, DemandTime, LaneFault, Mode, RUN_WORKER_LAUNCH, SHIP, last_fault, reviews,
    stamp,
};
use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::setup::{self, Outcome, Stage};
use crate::telemetry::{self, Span};
use crate::tokens;
use crate::work::{CloneOrigins, WorkerClone};
use crate::worktree::{Checkout, MERGE};

enum Interrupt {
    Listening(Signal),
    Stopped,
}

impl Interrupt {
    async fn wait(&mut self, duration: Duration) -> bool {
        let Self::Listening(signal) = self else {
            return true;
        };
        tokio::select! {
            biased;
            _ = signal.recv() => {
                *self = Self::Stopped;
                true
            },
            _ = tokio::time::sleep(duration) => false,
        }
    }
}

pub(super) async fn run(
    ctx: &Ctx,
    epoch: &Id,
    every: u64,
    key: &Path,
    lanes: &Path,
    settings: &Path,
) -> Result<(), Error> {
    let signal = signal(SignalKind::interrupt())
        .map_err(|e| Error::Input(format!("cannot listen for SIGINT: {e}")))?;
    let mut interrupt = Interrupt::Listening(signal);
    let every = Duration::from_secs(every);
    let mut setups = SetupLanes::default();
    let mut history = History::open(epoch)?;
    let mut notices = Notices::default();
    let mut registered = BTreeSet::new();
    while !interrupt.wait(Duration::ZERO).await {
        let began = Instant::now();
        let pass_time = SystemTime::now();
        eprintln!("cm run: pass at {}", stamp(tokens::now()));
        if let Err(error) =
            tokens::read_key(key).and_then(|key| tokens::renew(&key, epoch, 6 * 3600))
        {
            eprintln!("cm run: renewal: {error}");
        }
        if interrupt.wait(Duration::ZERO).await {
            break;
        }
        let config = Config::read(lanes, settings);
        if interrupt.wait(Duration::ZERO).await {
            break;
        }
        // A temporary settings error, or a new log directory, does not make
        // previously observed clone failures eligible for the watchdog.
        if let Ok(config) = &config {
            for (lane, settings) in &config.runner.lanes {
                if let Some(logs) = &settings.logs
                    && !logs.as_os_str().is_empty()
                {
                    let location = (lane.to_ascii_lowercase(), logs.clone());
                    if !registered.contains(&location) {
                        match history.register(lane, logs) {
                            Ok(()) => {
                                registered.insert(location);
                            }
                            Err(error) => {
                                eprintln!("cm run: cannot register setup logs on {lane}: {error}")
                            }
                        }
                    }
                }
            }
        }
        let mut printed = BTreeSet::new();
        let pass = Pass {
            config: config.as_ref(),
            notices: &mut notices,
            interrupt: &mut interrupt,
            setups: &mut setups,
            history: &mut history,
            printed: &mut printed,
            began: pass_time,
            every,
        };
        super::pass(ctx, epoch, Mode::Loop(pass)).await?;
        setups.print_holds(&mut printed);
        if interrupt.wait(every.saturating_sub(began.elapsed())).await {
            break;
        }
    }
    Ok(())
}

pub(super) struct Pass<'a> {
    config: Result<&'a Config, &'a Error>,
    notices: &'a mut Notices,
    interrupt: &'a mut Interrupt,
    setups: &'a mut SetupLanes,
    history: &'a mut History,
    printed: &'a mut BTreeSet<String>,
    began: SystemTime,
    every: Duration,
}

struct Config {
    table: crate::lanes::Lanes,
    runner: Settings,
    repositories: Option<BTreeMap<String, String>>,
}

impl Config {
    fn read(lanes: &Path, settings: &Path) -> Result<Self, Error> {
        // A broken lane table prevents account lookup, but the runner can
        // still report malformed dates and duplicate entries on every pass.
        let table = read_lanes(lanes);
        let runner = read_settings(settings, SettingsFor::Loop(table.as_ref().ok()));
        let (table, runner) = match (table, runner) {
            (Ok(table), Ok(runner)) => (table, runner),
            (Err(lanes), Err(settings)) => {
                return Err(Error::Input(format!(
                    "lanes: {lanes}. settings: {settings}"
                )));
            }
            (Err(error), _) => return Err(Error::Input(format!("lanes: {error}"))),
            (_, Err(error)) => return Err(Error::Input(format!("settings: {error}"))),
        };
        let invalid = |error| Error::Input(format!("settings: {}: {error}", settings.display()));
        let repositories = runner.repository_origins().map_err(invalid)?;
        if repositories.is_none() && runner.lane(MERGE).is_some() {
            return Err(invalid(Error::Input(
                "the merge lane requires [repositories] so cm can claim before cloning".to_owned(),
            )));
        }
        Ok(Self {
            table,
            runner,
            repositories,
        })
    }
}

struct PlannedLane<'a, 'c> {
    row: &'a types::LaneDemand,
    cards: &'a [String],
    ready: Ready<'c>,
    entry: Option<&'c PushThrough>,
    budget: Budget,
}

impl Pass<'_> {
    // Record every failed read before checking for interrupts, even when the
    // loop already printed this outage on a previous pass.
    pub(super) fn read<T>(&mut self, trace: &Span, read: Read, result: &Result<T, Error>) {
        if result.is_err() {
            trace.error(super::DUTY_FAILED);
        }
        self.notices.read(read, result);
    }

    pub(super) async fn interrupted(&mut self) -> bool {
        // Give the reactor a turn to deliver signals after synchronous Git and file
        // operations, even when the next API call would otherwise start immediately.
        self.interrupt.wait(Duration::ZERO).await
    }

    pub(super) fn refresh_setups(&mut self, events: &[types::Logged]) {
        self.history.recover(events);
        self.refresh_outcomes();
    }

    fn refresh_outcomes(&mut self) {
        self.history.refresh();
        self.setups.refresh(self.history, self.every);
        self.setups.print_holds(self.printed);
    }

    pub(super) async fn work(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &[types::LaneDemand],
        events: &types::Events,
        demand: DemandTime,
        trace: &Span,
    ) -> Result<(), Error> {
        if self.interrupted().await {
            return Ok(());
        }
        if !lanes.iter().any(|lane| lane.capacity_left.is_some()) {
            self.notices.demand(lanes);
            return Ok(());
        }
        let board = async { call!(with(epoch, "read")?, get_board, epoch.as_str(), None) }.await;
        self.read(trace, Read::Board, &board);
        if self.interrupted().await {
            return Ok(());
        }
        let mut faulted = Vec::new();
        let in_flight = if let Ok(board) = board {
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
            if let Err(error) = super::faults(
                ctx,
                epoch,
                lanes,
                &events.entries,
                demand.received,
                &mut faulted,
                |id| self.history.failure(id).is_some(),
            )
            .await
            {
                trace.error(super::DUTY_FAILED);
                eprintln!("cm run: faults: {error}");
            }
            let in_flight = self
                .starts(ctx, epoch, lanes, events, demand, &faulted)
                .await;
            self.refresh_outcomes();
            in_flight
        } else {
            // The board gates starts. Demand and events still suffice for stalls.
            super::pending_cards(lanes, &events.entries, demand, Some(self.history))
        };
        if self.interrupted().await {
            return Ok(());
        }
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

    async fn starts<'a>(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &'a [types::LaneDemand],
        events: &types::Events,
        demand: DemandTime,
        faulted: &[LaneFault],
    ) -> BTreeSet<&'a str> {
        let mut in_flight = BTreeSet::new();
        let mut history = history::History::read(&events.entries);
        let mut planned = Vec::new();
        for row in lanes.iter().filter(|row| row.capacity_left.is_some()) {
            let lane = row.lane.as_str();
            if row.claimable.is_empty() {
                continue;
            }
            if self.interrupt.wait(Duration::ZERO).await {
                return in_flight;
            }
            let pending = history.pending(&events.entries, row, demand, Some(self.history));
            in_flight.extend(row.claimable.iter().take(pending).map(String::as_str));
            if pending >= row.claimable.len() {
                continue;
            }
            if let Some(fault) = faulted.iter().find(|f| same(&f.lane, lane)) {
                self.notices.fault(lane, &fault.reason);
                continue;
            }
            if same(lane, SHIP)
                || matches!(
                    self.setups.starts(self.history, lane, self.began),
                    Starts::Hold
                )
            {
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
                Ok(limit) => limit,
                Err(error) => {
                    self.notices.fault(lane, error);
                    continue;
                }
            };
            let cards = super::candidates(row, pending);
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
            let ready = match Ready::lane(config, lane) {
                Ok(ready) => ready,
                Err(error) => {
                    self.notices.fault(lane, error);
                    continue;
                }
            };
            let entry = match config.runner.entries.get(&ready.account().to_string()) {
                Some(AccountEntry::Invalid) => {
                    self.notices.clear_weekly(lane);
                    continue;
                }
                Some(AccountEntry::Valid(entry)) => Some(entry),
                None => None,
            };
            planned.push(PlannedLane {
                row,
                cards,
                ready,
                entry,
                budget,
            });
        }
        let mut gauges = BTreeMap::new();
        for plan in planned.iter().filter(|plan| !plan.cards.is_empty()) {
            let account = plan.ready.account();
            if let Entry::Vacant(entry) = gauges.entry(account) {
                if self.interrupt.wait(Duration::ZERO).await {
                    return in_flight;
                }
                let profile_dir = plan
                    .ready
                    .profile
                    .as_ref()
                    .map(|profile| profile.path.as_path());
                entry.insert(Gate::read(account, profile_dir));
            }
        }

        // Use observed holds for notices only. The clock may reach an entry's
        // start before another lane on the same account gets its turn.
        let mut holds = BTreeMap::new();
        let mut waiting = Vec::new();
        'lanes: for mut plan in planned {
            let lane = plan.row.lane.as_str();
            let ready = &plan.ready;
            let account = ready.account();
            let Some(gauge) = gauges.get_mut(&account) else {
                // A full lane alone does not trigger a gauge read.
                continue;
            };
            for card in plan.cards {
                if plan.budget.slots() == 0 {
                    if let Some((limit, release)) = plan.budget.hold() {
                        self.notices.ceiling(lane, limit, release);
                    }
                    continue 'lanes;
                }
                if self.interrupt.wait(Duration::ZERO).await {
                    return in_flight;
                }
                // This is the final setup hold check for this card, before we
                // draw a launch ID. Once it passes, the start is in flight.
                // A third failure recorded later holds the lane's next card.
                self.refresh_outcomes();
                let retry = match self.setups.starts(self.history, lane, self.began) {
                    Starts::Open => false,
                    Starts::Hold => break,
                    Starts::Retry => true,
                };
                let launch = match Id::random() {
                    Ok(launch) => launch,
                    Err(error) => {
                        eprintln!("cm run: starts: {lane}: no launch randomness: {error}");
                        break;
                    }
                };
                match gauge.permission(account, plan.entry, OffsetDateTime::now_utc()) {
                    Permission::Hold(detail) => {
                        holds.insert(account, detail);
                        break;
                    }
                    Permission::PushThrough(_) => {
                        holds.remove(&account);
                    }
                    Permission::Start => {}
                }
                let mut pushed_through = None;
                let trace = Span::new(
                    "cm.start",
                    Some(telemetry::Launch {
                        id: Some(launch.as_str()),
                        card: None,
                        lane,
                        account: Some(&account.to_string()),
                    }),
                );
                trace.requested_card(card);
                let started =
                    trace
                        .result(async {
                            let confirmed =
                                confirm_start(epoch, lane, &launch, &mut plan.budget, |now| {
                                    match gauge.permission(account, plan.entry, now) {
                                        Permission::Start => true,
                                        Permission::PushThrough(end) => {
                                            pushed_through = Some(end);
                                            true
                                        }
                                        Permission::Hold(detail) => {
                                            holds.insert(account, detail);
                                            false
                                        }
                                    }
                                })
                                .await?;
                            if !confirmed {
                                trace.outcome("authorization_expired");
                                return Ok(None);
                            }
                            in_flight.insert(card.as_str());
                            self.history.confirm(lane, &launch, ready.logs);
                            launch_worker(ctx, epoch, lane, ready, card, &launch, &events.entries)
                                .map(Some)
                        })
                        .await;
                if let Some(end) = pushed_through {
                    // Even a refused start used the entry. If it expires,
                    // the next hold needs an explanation.
                    self.notices.clear_weekly(lane);
                    gauge.announce(account, end);
                }
                match started {
                    Ok(None) => break,
                    Ok(Some(Launch::SetupFailed { at, outcome })) => {
                        trace.error("setup failed");
                        self.history.record(&launch, at, outcome);
                        break;
                    }
                    Ok(Some(Launch::Worker)) => {
                        self.notices.started(lane);
                        if retry {
                            break;
                        }
                    }
                    Err(error) => {
                        eprintln!("cm run: starts: {lane} launch={launch} card={card}: {error}");
                    }
                }
            }
            if plan
                .row
                .claimable
                .iter()
                .any(|card| !in_flight.contains(card.as_str()))
            {
                // Preserve a hold this lane saw even if the entry opens later.
                waiting.push((lane, account, holds.get(&account).cloned()));
            }
        }
        // A later lane may be the first to encounter an account's weekly hold.
        for (lane, account, observed) in waiting {
            if let Some(detail) = observed.as_ref().or_else(|| holds.get(&account)) {
                self.notices.weekly(lane, account, detail);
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
    harnesses: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    lanes: BTreeMap<String, Lane>,
    #[serde(skip)]
    entries: BTreeMap<String, AccountEntry>,
    repositories: Option<BTreeMap<String, toml::Value>>,
    #[serde(skip)]
    malformed_ceilings: BTreeMap<String, Vec<String>>,
}

enum AccountEntry {
    Valid(PushThrough),
    Invalid,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RunSettings {
    #[serde(deserialize_with = "read_ceiling")]
    ceiling: usize,
}

impl Default for RunSettings {
    fn default() -> Self {
        Self {
            ceiling: DEFAULT_CEILING,
        }
    }
}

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

impl Settings {
    fn repository_origins(&self) -> Result<Option<BTreeMap<String, String>>, Error> {
        let Some(entries) = &self.repositories else {
            return Ok(None);
        };
        let mut origins = BTreeMap::new();
        let mut seen = BTreeMap::new();
        let mut problems = Vec::new();
        for (repository, origin) in entries {
            let key = repository.to_ascii_lowercase();
            if let Some(first) = seen.insert(key.clone(), repository) {
                problems.push(format!(
                    "repositories entry {repository:?} names the same repository as {first:?}"
                ));
            }
            match origin.as_str() {
                Some(origin) if has_inline_credentials(origin) => problems.push(format!(
                    "repositories entry {repository:?}: origin must not contain inline credentials"
                )),
                Some(origin) if absolute_or_remote(origin) => {
                    origins.insert(key, origin.to_owned());
                }
                _ => problems.push(format!(
                    "repositories entry {repository:?}: origin must be an absolute path or a network address"
                )),
            }
        }
        // The worker receives the entire map and its fallback in its process arguments.
        for (lane, settings) in &self.lanes {
            if settings
                .origin
                .as_deref()
                .is_some_and(has_inline_credentials)
            {
                problems.push(format!(
                    "lane {lane:?}: origin must not contain inline credentials"
                ));
            }
        }
        if problems.is_empty() {
            Ok(Some(origins))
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

    fn ceiling(&self, lane: &str) -> Result<NonZeroUsize, Error> {
        let mut problems = self
            .malformed_ceilings
            .get(&lane.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        let mut values = self
            .lanes
            .iter()
            .filter(|(name, _)| same(name, lane))
            .filter_map(|(_, config)| config.ceiling.as_ref());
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
            Ok(limit)
        } else {
            Err(Error::Input(problems.join(". ")))
        }
    }

    fn read_entries(
        &mut self,
        value: &Spanned<DeValue<'_>>,
        mode: SettingsFor<'_>,
        path: &Path,
        input: &str,
    ) {
        let (command, table) = match mode {
            SettingsFor::Loop(table) => ("cm run", table),
            SettingsFor::Worker(table) => ("cm work", Some(table)),
            SettingsFor::Explicit => return,
        };
        let (entries, array) = match value.get_ref() {
            DeValue::Array(entries) => (entries.as_ref(), true),
            _ => (std::slice::from_ref(value), false),
        };
        if entries.is_empty() {
            return;
        }
        let mut accounts = BTreeSet::new();
        for row in table.into_iter().flat_map(|table| &table.body.lanes) {
            let (lane, harness) = match row {
                types::LaneRow::ModelLane(row) => (&row.lane.name, Some(&row.kit.harness)),
                types::LaneRow::PersonLane(row) => {
                    (&row.lane.name, row.kit.as_ref().map(|kit| &kit.harness))
                }
                types::LaneRow::ScriptLane(row) => {
                    (&row.lane.name, row.kit.as_ref().map(|kit| &kit.harness))
                }
            };
            let Some(harness) = harness else {
                continue;
            };
            let profile = self.lane(lane).and_then(|config| config.profile.as_deref());
            match Account::for_harness(harness, profile) {
                Ok(account) => {
                    accounts.insert(account.to_string());
                }
                Err(error) => eprintln!("{command}: settings: {}: {lane}: {error}", path.display()),
            }
        }
        let mut seen = BTreeSet::new();
        let mut duplicates = BTreeSet::new();
        for name in entries
            .iter()
            .filter_map(|entry| entry.get_ref().get("account")?.get_ref().as_str())
        {
            if !seen.insert(name) {
                duplicates.insert(name);
            }
        }
        for (index, entry) in entries.iter().enumerate() {
            let mut faults = Vec::new();
            if !array {
                faults.push(EntryError::ExpectedArray);
            }
            let mut name = None;
            let mut from = None;
            let mut until = None;
            if let Some(fields) = entry.get_ref().as_table() {
                for field in fields
                    .keys()
                    .map(|key| key.get_ref().as_ref())
                    .filter(|key| !matches!(*key, "account" | "from" | "until"))
                {
                    faults.push(EntryError::UnknownKey(diagnostic_text(field)));
                }
                name = fields
                    .get("account")
                    .and_then(|value| value.get_ref().as_str());
                match name {
                    Some(name) => {
                        if table.is_some() && !accounts.contains(name) {
                            faults.push(EntryError::UnknownAccount);
                        }
                        if duplicates.contains(name) {
                            faults.push(EntryError::DuplicateAccount);
                        }
                    }
                    None => faults.push(EntryError::MissingAccount),
                }
                if let Some(value) = fields.get("from") {
                    from = entry_time("from", value.get_ref(), &mut faults);
                } else {
                    faults.push(EntryError::MissingFrom);
                }
                until = fields
                    .get("until")
                    .and_then(|value| entry_time("until", value.get_ref(), &mut faults));
            } else {
                faults.push(EntryError::ExpectedTable);
            }
            if faults.is_empty()
                && let (Some(name), Some(from)) = (name, from)
            {
                self.entries.insert(
                    name.to_owned(),
                    AccountEntry::Valid(PushThrough { from, until }),
                );
                continue;
            }
            let label = name
                .map(diagnostic_text)
                .map_or_else(String::new, |name| format!(" ({name:?})"));
            let action = match name.filter(|name| accounts.contains(*name)) {
                Some(name) => {
                    self.entries.insert(name.to_owned(), AccountEntry::Invalid);
                    ". Starts held for this account"
                }
                None => "",
            };
            let suggestion = if faults
                .iter()
                .any(|fault| matches!(fault, EntryError::MissingFrom))
            {
                let today = time::OffsetDateTime::now_utc().date().to_string();
                let account = toml::Value::String(
                    name.map(diagnostic_text).unwrap_or("<account>").to_owned(),
                );
                let end = until.map_or_else(String::new, |until| format!(", until = \"{until}\""));
                format!(
                    ". Add from, for example {{ account = {account}, from = \"{today}\"{end} }}"
                )
            } else {
                String::new()
            };
            let faults = faults
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(". ");
            let entry = EntryText { entry, input };
            eprintln!(
                "{command}: settings: {}: push_through entry {}{label}: {faults}{action}. Got {entry}{suggestion}",
                path.display(),
                index + 1
            );
        }
    }
}

enum EntryError<'a> {
    ExpectedArray,
    ExpectedTable,
    UnknownKey(&'a str),
    MissingAccount,
    UnknownAccount,
    DuplicateAccount,
    MissingFrom,
    TimeNotString(&'static str),
    InvalidTime(&'static str, &'a str, TimeError),
}

impl fmt::Display for EntryError<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ExpectedArray => f.write_str("push_through must be an array of entries"),
            Self::ExpectedTable => {
                f.write_str("expected a table with account, from and optional until")
            }
            Self::UnknownKey(key) => write!(f, "unknown key {key:?}"),
            Self::MissingAccount => f.write_str("account is required and must be a string"),
            Self::UnknownAccount => f.write_str("no lane in the lane table has this account"),
            Self::DuplicateAccount => f.write_str("account is named twice"),
            Self::MissingFrom => f.write_str("from is required"),
            Self::TimeNotString(field) => {
                write!(f, "{field} must be a date or RFC 3339 time string")
            }
            Self::InvalidTime(field, text, error) => {
                write!(
                    f,
                    "{field} {text:?} must be a date or RFC 3339 time: {error}"
                )
            }
        }
    }
}

fn entry_time<'a>(
    field: &'static str,
    value: &'a DeValue<'_>,
    faults: &mut Vec<EntryError<'a>>,
) -> Option<Timestamp> {
    let Some(text) = value.as_str() else {
        faults.push(EntryError::TimeNotString(field));
        return None;
    };
    match Timestamp::parse(text) {
        Ok(time) => Some(time),
        Err(error) => {
            faults.push(EntryError::InvalidTime(field, diagnostic_text(text), error));
            None
        }
    }
}

// An origin may be misplaced in a bad entry. Never echo source lines or
// address credentials, including in the account label and migration example.
fn diagnostic_text(text: &str) -> &str {
    if text.contains("://") {
        "<address omitted>"
    } else {
        text
    }
}

struct EntryText<'a, 'i> {
    entry: &'a Spanned<DeValue<'i>>,
    input: &'i str,
}

impl fmt::Display for EntryText<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let input = self.input;
        // Reconstruct tables and arrays from fields, never their source lines.
        // Use decoded strings so escapes cannot hide an address.
        match self.entry.get_ref() {
            DeValue::Table(table) => {
                f.write_str("{")?;
                for (index, (key, entry)) in table.iter().enumerate() {
                    let separator = if index == 0 { " " } else { ", " };
                    let name = key.get_ref().as_ref();
                    let shown = if name.contains("://") {
                        "<address omitted>"
                    } else {
                        &input[key.span()]
                    };
                    write!(f, "{separator}{shown} = ")?;
                    if name == "origin" {
                        f.write_str("<omitted>")?;
                    } else {
                        Self { entry, input }.fmt(f)?;
                    }
                }
                f.write_str(" }")
            }
            DeValue::Array(array) => {
                f.write_str("[")?;
                for (index, entry) in array.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{}", Self { entry, input })?;
                }
                f.write_str("]")
            }
            DeValue::String(text) => write!(f, "{:?}", diagnostic_text(text)),
            _ => f.write_str(&input[self.entry.span()]),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Lane {
    origin: Option<String>,
    worktrees: Option<PathBuf>,
    logs: Option<PathBuf>,
    profile: Option<String>,
    ceiling: Option<toml::Value>,
}

impl Lane {
    fn worktrees(&self) -> Option<&Path> {
        self.worktrees
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
    }
}

fn origin(config: Option<&Lane>) -> Result<&str, &'static str> {
    match config
        .and_then(|c| c.origin.as_deref())
        .filter(|s| !s.trim().is_empty())
    {
        None => Err("no origin in settings"),
        Some(origin) if absolute_or_remote(origin) => Ok(origin),
        Some(_) => Err("origin must be an absolute path or a network address"),
    }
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

#[derive(Clone, Copy)]
enum SettingsFor<'a> {
    Loop(Option<&'a crate::lanes::Lanes>),
    Worker(&'a crate::lanes::Lanes),
    Explicit,
}

fn read_settings(path: &Path, mode: SettingsFor<'_>) -> Result<Settings, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    parse_settings(text, path, mode).map_err(|(text, error)| {
        // TOML's display includes the entire source line, which may contain an origin URL.
        let message = error.message();
        if message == "duplicate key"
            && let Some(key) = error.span().and_then(|span| text.get(span))
        {
            return Error::Input(format!("{}: {message} {key}", path.display()));
        }
        // Serde's type errors can quote the unexpected value even without the source line.
        if let Some(detail) = message.strip_prefix("invalid type: ") {
            let message = match detail.rsplit_once(", expected ") {
                Some((_, expected)) => format!("invalid type, expected {expected}"),
                None => "invalid type".to_owned(),
            };
            return Error::Input(format!("{}: {message}", path.display()));
        }
        Error::Input(format!("{}: {message}", path.display()))
    })
}

fn parse_settings(
    mut text: String,
    path: &Path,
    mode: SettingsFor<'_>,
) -> Result<Settings, (String, toml::de::Error)> {
    let mut malformed = BTreeMap::<String, Vec<String>>::new();
    loop {
        // Inspect push_through before Serde can interpret a literal datetime
        // marker key as a datetime and lose the account that must be held.
        let parsed = DeTable::parse(&text).and_then(|mut root| {
            let entries = root.get_mut().remove("push_through");
            let mut runner = Settings::deserialize(Deserializer::from(root))?;
            if let Some(value) = entries {
                runner.read_entries(&value, mode, path, &text);
            }
            Ok(runner)
        });
        match parsed {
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

fn profile<'a, T: From<&'a str>>(account: Account<'a>) -> Result<Option<Profile<T>>, Error> {
    match account {
        Account::Codex => Ok(None),
        Account::Claude(name) => Profile::read(name).map(Some),
    }
}

fn account_for(profile: Option<&Profile<String>>) -> Account<'_> {
    profile.map_or(Account::Codex, |profile| Account::Claude(&profile.name))
}

pub(crate) struct WorkerPlan {
    pub(crate) dir: PathBuf,
    pub(crate) clone: Option<WorkerClone>,
    pub(crate) command: Vec<String>,
    pub(crate) adopts: bool,
    start: ManualStart,
}

enum ManualStart {
    Unmetered,
    Metered {
        profile: Option<Profile<String>>,
        entry: Option<PushThrough>,
    },
}

impl WorkerPlan {
    pub(crate) fn explicit(dir: PathBuf, command: Vec<String>) -> Self {
        Self {
            dir,
            clone: None,
            command,
            adopts: false,
            start: ManualStart::Unmetered,
        }
    }

    pub(crate) fn profile_dir(&self) -> Option<&Path> {
        match &self.start {
            ManualStart::Metered {
                profile: Some(profile),
                ..
            } => Some(&profile.path),
            _ => None,
        }
    }

    pub(crate) fn start_gate(&self) -> Option<WorkerGate<'_>> {
        let ManualStart::Metered { profile, entry } = &self.start else {
            return None;
        };
        let account = account_for(profile.as_ref());
        let gate = Gate::read_for("cm work", account, self.profile_dir());
        Some(WorkerGate {
            account,
            entry: entry.as_ref(),
            gate,
        })
    }
}

pub(crate) struct WorkerGate<'a> {
    account: Account<'a>,
    entry: Option<&'a PushThrough>,
    gate: Gate,
}

impl<'a> WorkerGate<'a> {
    pub(crate) fn authorize(mut self, lane: &'a Id) -> Result<Option<impl FnOnce() + 'a>, Error> {
        let account = self.account;
        match self
            .gate
            .permission(account, self.entry, OffsetDateTime::now_utc())
        {
            Permission::Start => Ok(None),
            Permission::PushThrough(end) => Ok(Some(move || self.gate.announce(account, end))),
            Permission::Hold(hold) => {
                eprintln!("cm work: {account} held ({}), lane {lane}", hold.detail);
                Err(Error::WorkerStartHeld {
                    lane: lane.clone(),
                    account: account.to_string(),
                })
            }
        }
    }
}

/// Resolve only the defaults used by a manual worker. Its output stays on the terminal.
pub(crate) fn manual(
    lane: &Id,
    launch: &Id,
    table: &crate::lanes::Lanes,
    settings: Option<&Path>,
    checkout: Checkout,
    command: Vec<String>,
) -> Result<WorkerPlan, Error> {
    let (head, kit) = table
        .body
        .lanes
        .iter()
        .map(|row| match row {
            types::LaneRow::ModelLane(row) => {
                let kit = &row.kit;
                (&row.lane, Some((&kit.harness, &kit.model, &kit.effort)))
            }
            types::LaneRow::PersonLane(row) => (
                &row.lane,
                row.kit
                    .as_ref()
                    .map(|kit| (&kit.harness, &kit.model, &kit.effort)),
            ),
            types::LaneRow::ScriptLane(row) => (
                &row.lane,
                row.kit
                    .as_ref()
                    .map(|kit| (&kit.harness, &kit.model, &kit.effort)),
            ),
        })
        .find(|(head, _)| same(&head.name, lane.as_str()))
        .ok_or_else(|| Error::UnknownWorkerLane(lane.clone()))?;
    let configured = if command.is_empty() {
        Some(kit.ok_or_else(|| Error::WorkerWithoutKit(lane.clone()))?)
    } else {
        None
    };
    let mode = if configured.is_some() {
        SettingsFor::Worker(table)
    } else {
        SettingsFor::Explicit
    };
    let mut runner = settings.map(|path| read_settings(path, mode)).transpose()?;
    let config = runner.as_ref().and_then(|s| s.lane(lane.as_str()));
    let checkout = match (checkout, config.and_then(Lane::worktrees)) {
        (Checkout::Default, Some(root)) => Checkout::find(Some(root.join(launch.as_str())))?,
        (checkout, _) => checkout,
    };
    let repositories = match &runner {
        Some(settings) if settings.repositories.is_some() && checkout.needs_origin()? => {
            settings.repository_origins()
        }
        _ => Ok(None),
    };
    let fallback = || {
        let url = origin(config)?;
        // With a map, repository_origins checks every fallback together.
        if matches!(repositories, Ok(None)) && has_inline_credentials(url) {
            return Err("origin must not contain inline credentials");
        }
        Ok(Some(url.to_owned()))
    };
    let (dir, origin) = match checkout {
        Checkout::Existing(dir) => (Ok(dir), Ok(None)),
        Checkout::Missing(dir) => (Ok(dir), fallback()),
        Checkout::Default => (Err("no worktrees in settings. Give --worktree"), fallback()),
    };
    let (command, profile, push_through) = match configured {
        Some((harness, model, effort)) => {
            let command = runner
                .as_ref()
                .and_then(|s| s.harness(harness))
                .map(|args| args.iter().map(|arg| fill(arg, model, effort)).collect())
                .ok_or_else(|| format!("harness {harness} has no command in settings"));
            let name = config.and_then(|lane| lane.profile.as_deref());
            let profile = Account::for_harness(harness, name)
                .map_err(|error| error.to_string())
                .and_then(|account| profile(account).map_err(|error| error.to_string()));
            let push_through = match (&profile, &mut runner) {
                (Ok(profile), Some(runner)) => {
                    let account = account_for(profile.as_ref()).to_string();
                    match runner.entries.remove(&account) {
                        Some(AccountEntry::Invalid) => {
                            Err(format!("invalid push_through for {account}"))
                        }
                        Some(AccountEntry::Valid(entry)) => Ok(Some(entry)),
                        None => Ok(None),
                    }
                }
                _ => Ok(None),
            };
            (command, profile, push_through)
        }
        None => (Ok(command), Ok(None), Ok(None)),
    };
    match (dir, origin, repositories, command, profile, push_through) {
        (Ok(dir), Ok(origin), Ok(repositories), Ok(command), Ok(profile), Ok(push_through)) => {
            Ok(WorkerPlan {
                clone: match (origin, repositories) {
                    (Some(fallback), Some(repositories)) => {
                        Some(WorkerClone::AfterClaim(CloneOrigins {
                            fallback,
                            repositories,
                        }))
                    }
                    (Some(origin), None) => Some(WorkerClone::BeforeClaim(origin)),
                    (None, Some(repositories)) => Some(WorkerClone::Pending(CloneOrigins {
                        fallback: git::git(
                            &dir,
                            &["config", "--local", "--get", "remote.origin.url"],
                        )?,
                        repositories,
                    })),
                    (None, None) => None,
                },
                dir,
                command,
                adopts: head.adopts,
                start: if configured.is_some() {
                    ManualStart::Metered {
                        entry: push_through,
                        profile,
                    }
                } else {
                    ManualStart::Unmetered
                },
            })
        }
        (dir, origin, repositories, command, profile, push_through) => Err(Error::WorkerSettings {
            lane: lane.clone(),
            problems: [
                dir.err().map(str::to_owned),
                origin.err().map(str::to_owned),
                repositories.err().map(|error| error.to_string()),
                command.err(),
                profile.err(),
                push_through.err(),
            ]
            .into_iter()
            .flatten()
            .collect(),
        }),
    }
}

struct Ready<'a> {
    origin: &'a str,
    repositories: Option<&'a BTreeMap<String, String>>,
    worktrees: &'a Path,
    attempt_roots: BTreeSet<&'a Path>,
    logs: &'a Path,
    profile: Option<Profile<&'a str>>,
    command: Vec<String>,
    direct: bool,
}

impl<'a> Ready<'a> {
    fn lane(config: &'a Config, lane: &str) -> Result<Self, Error> {
        let row = config.table.body.lanes.iter().find_map(|row| match row {
            types::LaneRow::ModelLane(row) if same(&row.lane.name, lane) => Some(row),
            _ => None,
        });
        let row = row.ok_or_else(|| Error::Input("no model row in the lane table".to_owned()))?;
        let kit = &row.kit;
        let repositories = config.repositories.as_ref();
        let settings = &config.runner;
        let config = settings.lane(lane);
        let command = settings.harness(&kit.harness);
        let origin = origin(config);
        let worktrees = config.and_then(Lane::worktrees);
        let logs = config
            .and_then(|c| c.logs.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let profile = Account::for_harness(
            &kit.harness,
            config.and_then(|lane| lane.profile.as_deref()),
        )
        .map_err(|error| Error::Input(error.to_string()))
        .and_then(profile);
        match (command, origin, worktrees, logs, profile) {
            (Some(args), Ok(origin), Some(worktrees), Some(logs), Ok(profile)) => Ok(Self {
                origin,
                repositories,
                worktrees,
                attempt_roots: settings
                    .lanes
                    .iter()
                    .filter(|(name, _)| !same(name, MERGE))
                    .filter_map(|(_, lane)| lane.worktrees.as_deref())
                    .filter(|root| !root.as_os_str().is_empty())
                    .collect(),
                logs,
                profile,
                command: args
                    .iter()
                    .map(|arg| fill(arg, &kit.model, &kit.effort))
                    .collect(),
                direct: row.lane.adopts,
            }),
            (command, origin, worktrees, logs, profile) => {
                let problems = [
                    command
                        .is_none()
                        .then(|| format!("harness {} has no command in settings", kit.harness)),
                    origin.err().map(str::to_owned),
                    worktrees
                        .is_none()
                        .then(|| "no worktrees in settings".to_owned()),
                    logs.is_none().then(|| "no logs in settings".to_owned()),
                    profile.err().map(|error| error.to_string()),
                ];
                Err(Error::Input(
                    problems
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(", "),
                ))
            }
        }
    }

    fn account(&self) -> Account<'a> {
        match &self.profile {
            Some(profile) => Account::Claude(profile.name),
            None => Account::Codex,
        }
    }

    #[allow(
        clippy::disallowed_methods,
        reason = "spawn-supervised will move the detached cm work launch"
    )]
    fn spawn(
        &self,
        epoch: &Id,
        lane: &str,
        card: &str,
        launch: &Id,
        clone: &Path,
        note: Option<&str>,
    ) -> Result<Launch, Error> {
        fs::create_dir_all(self.logs).map_err(|e| Error::io(self.logs, e))?;
        let status = setup::path(self.logs, launch);
        let status = std::path::absolute(&status).map_err(|e| Error::io(&status, e))?;
        if self.repositories.is_none()
            && let Err(error) = git::clone_into(clone, self.origin)
        {
            let outcome = Outcome::failed(Stage::BeforeClaim, &error);
            setup::publish(Some(&status), &outcome);
            return Ok(Launch::SetupFailed {
                at: SystemTime::now(),
                outcome,
            });
        }
        let log_path = log_path(self.logs, launch);
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| Error::io(&log_path, e))?;
        // The worker inherits the lock on its log until it exits. A new loop
        // process can tell whether the worker is still setting up after a restart.
        if let Err(error) = log.try_lock() {
            eprintln!("cm run: cannot track setup worker {launch}: {error}");
        }
        let stderr = log.try_clone().map_err(|e| Error::io(&log_path, e))?;
        let cm =
            std::env::current_exe().map_err(|e| Error::Input(format!("cannot find cm: {e}")))?;
        let tokens = tokens::root()?;
        let tokens = std::path::absolute(&tokens).map_err(|e| Error::io(&tokens, e))?;
        let mut command = tokio::process::Command::new(cm);
        command.args(["--epoch", epoch.as_str(), "work"]);
        if self.direct {
            command.arg("--direct");
        } else if !same(lane, MERGE) {
            for root in &self.attempt_roots {
                let path = std::path::absolute(root).map_err(|e| Error::io(root, e))?;
                command.arg("--attempts-in").arg(path);
            }
        }
        match self.repositories {
            Some(repositories) => {
                let origins = CloneOrigins {
                    fallback: self.origin.to_owned(),
                    repositories: repositories.clone(),
                };
                let arg = serde_json::to_string(&origins).map_err(|e| {
                    Error::Input(format!("could not pass clone origins to cm work: {e}"))
                })?;
                command.arg("--clone-origins").arg(arg);
            }
            None => {
                command.current_dir(clone);
            }
        }
        if let Some(note) = note {
            command.args(["--start-note", note]);
        }
        command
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
            .args(&self.command)
            .env(RUN_WORKER_LAUNCH, launch.as_str())
            .env("CM_TOKEN_DIR", tokens)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(stderr))
            .process_group(0);
        if let Some(profile) = &self.profile {
            command.env("CLAUDE_CONFIG_DIR", &profile.path);
        } else {
            command.env_remove("CLAUDE_CONFIG_DIR");
        }
        telemetry::runner_child(
            command.as_std_mut(),
            telemetry::Launch {
                id: Some(launch.as_str()),
                card: None,
                lane,
                account: Some(&self.account().to_string()),
            },
        );
        command.spawn().map_err(|e| Error::Tool {
            command: "cm work".to_owned(),
            why: e.to_string(),
        })?;
        // The loop watches setup only. Dropping the handle leaves the worker running.
        Ok(Launch::Worker)
    }
}

/// Git accepts both URLs and SSH addresses of the form `[user@]host:path`.
/// A slash before the first colon makes a relative argument a local path.
fn absolute_or_remote(origin: &str) -> bool {
    Path::new(origin).is_absolute()
        || origin
            .split_once(':')
            .is_some_and(|(host, path)| !host.is_empty() && !host.contains('/') && !path.is_empty())
}

fn has_inline_credentials(origin: &str) -> bool {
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
    budget: &mut Budget,
    authorize: impl FnOnce(OffsetDateTime) -> bool,
) -> Result<bool, Error> {
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let mut sent_at = None;
    let mut retried = false;
    let mut authorize = Some(|now| {
        if !authorize(now) {
            return false;
        }
        sent_at = Some(now.unix_timestamp().max(0) as u64);
        true
    });
    let attempt = || {
        let run = with(epoch, "run")?;
        let body = &body;
        let authorize = authorize.take();
        Ok(async move {
            // Client setup reads the token and can cross the boundary. Authorize
            // the first send here, then retry that same start even past expiry.
            if let Some(authorize) = authorize
                && !authorize(OffsetDateTime::now_utc())
            {
                return Ok(None);
            }
            call!(run, record_start, epoch.as_str(), lane, body).map(Some)
        })
    };
    let reply = api::patiently_with(attempt, || retried = true).await;
    // A refusal on a retry cannot rule out an earlier write under this launch.
    if let Some(at) = sent_at
        && (retried
            || !matches!(
                &reply,
                Err(Error::Refused(_) | Error::Token(_) | Error::Upgrade { .. })
            ))
    {
        budget.reserve(at);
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
    epoch: &Id,
    lane: &str,
    ready: &Ready<'_>,
    card: &str,
    launch: &Id,
    events: &[types::Logged],
) -> Result<Launch, Error> {
    let clone = ready.worktrees.join(launch.as_str());
    let clone = std::path::absolute(&clone).map_err(|e| Error::io(&clone, e))?;
    let warning = reviews::warning(card, events);
    let note = warning
        .as_ref()
        .filter(|warning| !warning.noted)
        .map(|warning| warning.line.as_str());
    let worker = ready.spawn(epoch, lane, card, launch, &clone, note)?;
    if let Launch::SetupFailed {
        outcome: Outcome::Failed { reason, .. },
        ..
    } = &worker
    {
        eprintln!("cm run: starts: {lane} launch={launch} card={card}: {reason}");
        return Ok(worker);
    }
    if let Some(warning) = warning {
        eprintln!("{}", warning.line);
    }
    let profile = ready.profile.as_ref().map(|profile| profile.name);
    let clone = clone.display().to_string();
    if let Err(error) = ctx.show(
        &serde_json::json!({"lane": lane, "launch": launch, "card": card, "profile": profile, "clone": clone}),
        || format!("lane={lane} launch={launch} card={card} profile={} clone={clone}", profile.unwrap_or("-")),
    ) {
        eprintln!("cm run: starts: {lane} launch={launch} card={card}: {error}");
    }
    Ok(worker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifies_bad_ceiling_lines_without_abandoning_other_settings() {
        let parse =
            |text| parse_settings(text, Path::new("settings.toml"), SettingsFor::Loop(None));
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
            "ceiling = 0",
            "ceiling = true",
            "ceiling = \"2\"",
            "ceiling = 2\nceiling = 3",
        ] {
            let text = format!("[lanes.\"one.build\"]\n{line}\n[lanes.two]\nceiling = 4\n");
            let settings = parse(text).unwrap_or_else(|(_, error)| panic!("{line}: {error}"));
            assert!(settings.ceiling("ONE.build").is_err(), "{line}");
            assert_eq!(settings.ceiling("two").unwrap().get(), 4, "{line}");
            assert_eq!(settings.ceiling("default").unwrap().get(), 6, "{line}");
        }
        for text in [
            "lanes.one.ceiling =\n[lanes.two]\nceiling = 4\n",
            "[lanes]\none.ceiling =\n[lanes.two]\nceiling = 4\n",
            "[lanes]\none.ceiling: 2\n[lanes.two]\nceiling = 4\n",
        ] {
            let settings = parse(text.to_owned()).unwrap();
            assert!(settings.ceiling("one").is_err());
            assert_eq!(settings.ceiling("two").unwrap().get(), 4);
        }
        assert!(parse("[lanes.one]\nceiling_extra: 2".to_owned()).is_err());
    }
}
