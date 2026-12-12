//! The loop owns each pass, one at a time. A start owns its API retries and, once
//! confirmed, its local launch. Interrupts are observed only outside that sequence.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::{self, OpenOptions};
use std::num::NonZeroUsize;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::signal::unix::{Signal, SignalKind, signal};

use super::gauge::{Account, Gate, Permission, ResetTime};
use super::history::{Budget, History};
use super::wait::{Hold, SharedFault, Wait, Waiting, Waits};
use super::{CEILING, CLAIM, LaneFault, Mode, last_fault, model};
use crate::Ctx;
use crate::api::{self, types};
use crate::error::Error;
use crate::git;
use crate::id::{Id, same};
use crate::plan::{call, with};
use crate::tokens;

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
    let mut waits = Waits::default();
    let mut launches = Launches::default();
    while !interrupt.wait(Duration::ZERO).await {
        let began = Instant::now();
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
        let pass = Pass {
            config,
            interrupt: &mut interrupt,
            waits: &mut waits,
            launches: &mut launches,
        };
        super::pass(ctx, epoch, Mode::Loop(pass)).await?;
        if interrupt.wait(every.saturating_sub(began.elapsed())).await {
            break;
        }
    }
    Ok(())
}

pub(super) struct Pass<'a> {
    config: Result<Config, Error>,
    interrupt: &'a mut Interrupt,
    waits: &'a mut Waits,
    launches: &'a mut Launches,
}

struct Config {
    table: crate::lanes::Lanes,
    runner: Settings,
    push_through: BTreeMap<String, ResetTime>,
}

impl Config {
    fn read(lanes: &Path, settings: &Path) -> Result<Self, Error> {
        let table = read_lanes(lanes).map_err(|error| Error::Input(format!("lanes: {error}")))?;
        let runner =
            read_settings(settings).map_err(|error| Error::Input(format!("settings: {error}")))?;
        let push_through = runner
            .push_through(&table)
            .map_err(|error| Error::Input(format!("settings: {}: {error}", settings.display())))?;
        Ok(Self {
            table,
            runner,
            push_through,
        })
    }
}

struct Launch {
    lane: String,
    card: String,
    at: u64,
}

#[derive(Default)]
struct Launches {
    lineage: String,
    pending: BTreeMap<String, Launch>,
}

impl Launches {
    fn observe(&mut self, events: &types::Events, history: &History, now: u64) {
        if self.lineage != events.lineage {
            self.pending.clear();
            self.lineage.clone_from(&events.lineage);
        }
        for event in &events.entries {
            if event.verb == types::VerbWord::Start
                && let Some(id) = &event.launch
                && let Some(launch) = self.pending.get_mut(&id.to_ascii_lowercase())
            {
                launch.at = event.at;
            }
        }
        self.pending
            .retain(|id, launch| now.saturating_sub(launch.at) < CLAIM && !history.claimed(id));
    }

    fn decisions<'a>(
        &self,
        lanes: &'a [types::LaneDemand],
        now: u64,
        read: Option<(&History, &types::Events)>,
    ) -> Vec<Decisions<'a>> {
        lanes
            .iter()
            .filter(|lane| lane.capacity_left.is_some())
            .map(|lane| self.decide(lane, now, read))
            .collect()
    }

    fn decide<'a>(
        &self,
        row: &'a types::LaneDemand,
        now: u64,
        read: Option<(&History, &types::Events)>,
    ) -> Decisions<'a> {
        let mut known = BTreeMap::new();
        let mut unknown = 0;
        if let Some((history, events)) = read {
            for event in history.unclaimed(&events.entries, &row.lane, now) {
                match event
                    .launch
                    .as_ref()
                    .and_then(|id| self.pending.get_key_value(&id.to_ascii_lowercase()))
                {
                    Some((id, launch)) => {
                        known.insert(id, launch);
                    }
                    None => unknown += 1,
                }
            }
        }
        // The demand count can cover starts missing from an event snapshot.
        // Use local targets for those when available, then fall back to card order.
        let mut extra = (row.starts_pending as usize).saturating_sub(known.len() + unknown);
        for (id, launch) in self.pending.iter().filter(|(_, launch)| {
            same(&launch.lane, &row.lane) && now.saturating_sub(launch.at) < CLAIM
        }) {
            if extra == 0 {
                break;
            }
            if let Entry::Vacant(entry) = known.entry(id) {
                entry.insert(launch);
                extra -= 1;
            }
        }
        unknown += extra;
        let mut room = (row.capacity_left.unwrap_or(0) as usize)
            .saturating_sub(known.len().saturating_add(unknown));
        let mut fallback = unknown;
        let mut in_flight = BTreeSet::new();
        let mut cards = Vec::new();
        for card in &row.claimable {
            if known.values().any(|start| same(&start.card, card)) {
                in_flight.insert(card.as_str());
            } else if fallback > 0 {
                fallback -= 1;
                in_flight.insert(card.as_str());
            } else if room > 0 {
                room -= 1;
                cards.push(card.as_str());
            }
        }
        Decisions {
            row,
            cards,
            hold: None,
            in_flight,
        }
    }
}

struct Decisions<'a> {
    row: &'a types::LaneDemand,
    cards: Vec<&'a str>,
    hold: Option<Hold>,
    in_flight: BTreeSet<&'a str>,
}

impl Decisions<'_> {
    fn waiting(&self) -> impl Iterator<Item = Waiting<'_>> {
        self.row.claimable.iter().map(|card| Waiting {
            lane: &self.row.lane,
            card,
            wait: if self.in_flight.contains(card.as_str()) {
                Wait::InFlight
            } else if let Some(hold) = &self.hold {
                Wait::Held(hold)
            } else {
                Wait::Unexplained
            },
        })
    }
}

struct PlannedLane<'a, 'c, 'd> {
    name: &'a str,
    ready: Ready<'c>,
    until: Option<&'c ResetTime>,
    budget: Budget,
    decisions: &'d mut Decisions<'a>,
}

impl Pass<'_> {
    pub(super) async fn interrupted(&mut self) -> bool {
        // Give the reactor a turn to deliver signals after synchronous Git and file
        // operations, even when the next API call would otherwise start immediately.
        self.interrupt.wait(Duration::ZERO).await
    }

    pub(super) fn unread(&mut self) {
        self.waits.unread();
    }

    pub(super) fn events_unread(&mut self, lanes: &[types::LaneDemand], why: &str, now: u64) {
        let hold = Hold::shared_fault(SharedFault::Events, why.to_owned());
        let mut decisions = self.launches.decisions(lanes, now, None);
        for decision in &mut decisions {
            decision.hold = Some(hold.clone());
        }
        self.waits.observe(
            decisions.iter().flat_map(Decisions::waiting),
            None,
            Instant::now(),
            now,
            |line| eprintln!("{line}"),
        );
    }

    pub(super) async fn work(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        lanes: &[types::LaneDemand],
        events: &types::Events,
        now: u64,
    ) -> Result<(), Error> {
        let mut history = History::read(&events.entries);
        self.launches.observe(events, &history, now);
        let mut decisions = self
            .launches
            .decisions(lanes, now, Some((&history, events)));

        if !decisions.is_empty() {
            let board = async { call!(with(epoch, "read")?, get_board, epoch.as_str()) }.await;
            if self.interrupted().await {
                return Ok(());
            }
            match board {
                Ok(board) => {
                    let mut faulted: Vec<_> = board
                        .lanes
                        .into_iter()
                        .filter(|lane| lane.paused)
                        .map(|lane| LaneFault {
                            reason: last_fault(&events.entries, &lane.lane)
                                .map_or("lane is paused", |(_, reason)| reason)
                                .to_owned(),
                            lane: lane.lane,
                        })
                        .collect();
                    if let Err(error) =
                        super::faults(ctx, epoch, lanes, &events.entries, now, &mut faulted).await
                    {
                        eprintln!("cm run: faults: {error}");
                    }
                    self.starts(
                        ctx,
                        epoch,
                        &mut decisions,
                        (&mut history, events),
                        now,
                        &faulted,
                    )
                    .await;
                }
                Err(error) => {
                    let hold = Hold::shared_fault(
                        SharedFault::Board,
                        format!("could not read paused lanes: {error}"),
                    );
                    for decision in &mut decisions {
                        decision.hold = Some(hold.clone());
                    }
                }
            }
        }
        if self.interrupted().await {
            return Ok(());
        }

        let stalls = self.waits.observe(
            decisions.iter().flat_map(Decisions::waiting),
            Some(events),
            Instant::now(),
            tokens::now(),
            |line| eprintln!("{line}"),
        );
        for (lane, card, since) in stalls {
            if self.interrupted().await {
                break;
            }
            if super::file_stall(ctx, epoch, lane, card, since).await? {
                self.waits.stalled(lane, card);
            }
        }
        Ok(())
    }

    async fn starts<'a>(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        decisions: &mut [Decisions<'a>],
        (history, events): (&mut History, &types::Events),
        now: u64,
        faulted: &[LaneFault],
    ) {
        let mut planned = Vec::new();
        for decision in &mut *decisions {
            let row = decision.row;
            let lane = row.lane.as_str();
            if row.claimable.is_empty() {
                continue;
            }
            if self.interrupt.wait(Duration::ZERO).await {
                return;
            }
            if let Some(fault) = faulted.iter().find(|fault| same(&fault.lane, lane)) {
                decision.hold = Some(Hold::fault(lane, fault.reason.clone()));
                continue;
            }
            if !model(row) {
                continue;
            }
            let config = match &self.config {
                Ok(config) => config,
                Err(error) => {
                    decision.hold = Some(Hold::shared_fault(
                        SharedFault::Configuration,
                        error.to_string(),
                    ));
                    continue;
                }
            };
            let limit = match config.runner.ceiling(lane) {
                Ok(limit) => limit,
                Err(error) => {
                    decision.hold = Some(Hold::fault(lane, error.to_string()));
                    continue;
                }
            };
            if decision.cards.is_empty() {
                continue;
            }
            history.resolve_leases(epoch, lane, events, now).await;
            let budget = history.budget(&events.entries, lane, now, limit);
            if budget.slots() == 0 {
                decision.hold = ceiling_hold(lane, budget);
                continue;
            }
            let ready = match Ready::lane(&config.table, &config.runner, lane) {
                Ok(ready) => ready,
                Err(error) => {
                    decision.hold = Some(Hold::fault(lane, error.to_string()));
                    continue;
                }
            };
            let until = config.push_through.get(&ready.account().to_string());
            planned.push(PlannedLane {
                name: lane,
                ready,
                until,
                budget,
                decisions: decision,
            });
        }

        let mut gauges = BTreeMap::new();
        for plan in &planned {
            let account = plan.ready.account();
            if let Entry::Vacant(entry) = gauges.entry(account) {
                if self.interrupt.wait(Duration::ZERO).await {
                    return;
                }
                let profile_dir = plan
                    .ready
                    .profile
                    .as_ref()
                    .map(|profile| profile.path.as_path());
                entry.insert(Gate::read(account, profile_dir).await);
            }
        }

        for plan in planned {
            let PlannedLane {
                name: lane,
                ready,
                until,
                mut budget,
                decisions,
            } = plan;
            let account = ready.account();
            let Some(gauge) = gauges.get_mut(&account) else {
                decisions.hold = Some(Hold::fault(lane, format!("{account} has no weekly gauge")));
                continue;
            };
            for &card in decisions.cards.iter().take(budget.slots()) {
                if self.interrupt.wait(Duration::ZERO).await {
                    return;
                }
                if matches!(
                    gauge.permission(account, until, tokens::now()),
                    Permission::Hold
                ) {
                    break;
                }
                let launch = match Id::random() {
                    Ok(launch) => launch,
                    Err(error) => {
                        decisions.hold =
                            Some(Hold::fault(lane, format!("no launch randomness: {error}")));
                        break;
                    }
                };

                let mut pushed_through = None;
                let mut sent_at = None;
                let started = start(ctx, epoch, lane, card, &launch, &ready, || {
                    let now = tokens::now();
                    match gauge.permission(account, until, now) {
                        Permission::Start => {}
                        Permission::PushThrough(until) => pushed_through = Some(until),
                        Permission::Hold => return false,
                    }
                    sent_at = Some(now);
                    true
                })
                .await;
                if let Some(until) = pushed_through {
                    gauge.announce(account, until);
                }
                if let Some(at) = sent_at
                    && !matches!(
                        &started,
                        Err(Error::Refused(_) | Error::Token(_) | Error::Upgrade { .. })
                    )
                {
                    budget.reserve(at);
                    decisions.in_flight.insert(card);
                    self.launches.pending.insert(
                        launch.as_str().to_owned(),
                        Launch {
                            lane: lane.to_owned(),
                            card: card.to_owned(),
                            at,
                        },
                    );
                }
                if let Err(error) = started {
                    eprintln!("cm run: starts: {lane} launch={launch} card={card}: {error}");
                }
                if gauge.hold().is_some() {
                    break;
                }
            }
            if gauge.hold().is_none()
                && decisions.hold.is_none()
                && decisions
                    .cards
                    .iter()
                    .any(|card| !decisions.in_flight.contains(card))
            {
                decisions.hold = ceiling_hold(lane, budget);
            }
        }

        if let Ok(config) = &self.config
            && gauges.values().any(|gauge| gauge.hold().is_some())
        {
            for decision in decisions {
                let lane = &decision.row.lane;
                if decision.hold.is_some()
                    || !model(decision.row)
                    || decision.in_flight.len() == decision.row.claimable.len()
                {
                    continue;
                }
                let Some(row) = model_row(&config.table, lane) else {
                    continue;
                };
                let profile = config.runner.lane(lane).and_then(|c| c.profile.as_deref());
                match Account::for_harness(&row.kit.harness, profile) {
                    Ok(account) => {
                        decision.hold = gauges.get(&account).and_then(Gate::hold).cloned();
                    }
                    Err(error) => decision.hold = Some(Hold::fault(lane, error.to_string())),
                }
            }
        }
    }
}

fn ceiling_hold(lane: &str, budget: Budget) -> Option<Hold> {
    budget
        .hold()
        .map(|(limit, release)| Hold::ceiling(lane, limit, release))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    harnesses: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    lanes: BTreeMap<String, Lane>,
    #[serde(default)]
    push_through: Vec<toml::Value>,
    #[serde(skip)]
    malformed_ceilings: BTreeMap<String, Vec<String>>,
}

impl Settings {
    fn lane(&self, lane: &str) -> Option<&Lane> {
        self.lanes
            .iter()
            .find_map(|(name, config)| same(name, lane).then_some(config))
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
        let mut limit = CEILING;
        if let Some(value) = values.next() {
            match ceiling_value(value) {
                Ok(value) => limit = value,
                Err(error) => problems.push(error.to_string()),
            }
        }
        for value in values {
            problems.push(format!("ceiling is specified again as {value}"));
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

    fn push_through(
        &self,
        table: &crate::lanes::Lanes,
    ) -> Result<BTreeMap<String, ResetTime>, Error> {
        let mut entries = BTreeMap::new();
        if self.push_through.is_empty() {
            return Ok(entries);
        }
        let mut accounts = BTreeSet::new();
        let mut unassigned = Vec::new();
        for row in &table.body.lanes {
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
                Err(error) => unassigned.push((lane, error)),
            }
        }
        let mut seen = BTreeSet::new();
        let mut problems = Vec::new();
        for (index, entry) in self.push_through.iter().enumerate() {
            let label = format!("push_through entry {}", index + 1);
            let Some(fields) = entry.as_table() else {
                problems.push(format!(
                    "{label} {entry}: expected a table with account and until"
                ));
                continue;
            };
            let name = fields.get("account").and_then(toml::Value::as_str);
            let label = match name {
                Some(name) => format!("{label} ({name:?})"),
                None => label,
            };
            let mut problem = |why| problems.push(format!("{label}: {why}"));
            for field in fields
                .keys()
                .filter(|key| !matches!(key.as_str(), "account" | "until"))
            {
                problem(format!("unknown key {field:?}"));
            }
            match name {
                Some(name) => {
                    if !accounts.contains(name) {
                        problem(format!("no lane in the lane table has account {name:?}"));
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
            if let (Some(name), Some(until)) = (name, until) {
                entries.insert(name.to_owned(), until);
            }
        }
        if problems.is_empty() {
            Ok(entries)
        } else {
            // Refusing the settings skips Ready, which normally explains these lane errors.
            problems.extend(
                unassigned
                    .into_iter()
                    .map(|(lane, error)| format!("{lane}: {error}")),
            );
            Err(Error::Input(problems.join(". ")))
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

fn read_lanes(path: &Path) -> Result<crate::lanes::Lanes, Error> {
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
        other => Err(Error::Input(format!(
            "ceiling must be a positive integer, got {other}"
        ))),
    }
}

fn read_settings(path: &Path) -> Result<Settings, Error> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
    parse_settings(text).map_err(|e| Error::Input(format!("{}: {e}", path.display())))
}

fn parse_settings(mut text: String) -> Result<Settings, toml::de::Error> {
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
                    return Err(error);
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

struct Profile<'a> {
    name: &'a str,
    path: PathBuf,
}

impl<'a> Profile<'a> {
    fn read(name: &'a str) -> Result<Self, Error> {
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
        Ok(Self { name, path })
    }
}

struct Ready<'a> {
    origin: &'a str,
    worktrees: &'a Path,
    logs: &'a Path,
    profile: Option<Profile<'a>>,
    command: Vec<String>,
    direct: bool,
}

fn model_row<'a>(
    table: &'a crate::lanes::Lanes,
    lane: &str,
) -> Option<&'a types::LaneRowModelLane> {
    table.body.lanes.iter().find_map(|row| match row {
        types::LaneRow::ModelLane(row) if same(&row.lane.name, lane) => Some(row),
        _ => None,
    })
}

impl<'a> Ready<'a> {
    fn lane(
        table: &crate::lanes::Lanes,
        settings: &'a Settings,
        lane: &str,
    ) -> Result<Self, Error> {
        let row = model_row(table, lane)
            .ok_or_else(|| Error::Input("no model row in the lane table".to_owned()))?;
        let kit = &row.kit;
        let config = settings.lane(lane);
        let command = settings
            .harnesses
            .get(&kit.harness)
            .filter(|args| args.first().is_some_and(|program| !program.is_empty()));
        let origin = config
            .and_then(|c| c.origin.as_deref())
            .filter(|s| !s.trim().is_empty());
        let worktrees = config
            .and_then(|c| c.worktrees.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let logs = config
            .and_then(|c| c.logs.as_deref())
            .filter(|p| !p.as_os_str().is_empty());
        let profile = config.and_then(|c| c.profile.as_deref());
        let profile = Account::for_harness(&kit.harness, profile)
            .map_err(|error| Error::Input(error.to_string()))
            .and_then(|account| match account {
                Account::Codex => Ok(None),
                Account::Claude(name) => Profile::read(name).map(Some),
            });
        let origin = match origin {
            None => Err("no origin in settings"),
            Some(origin) if absolute_or_remote(origin) => Ok(origin),
            Some(_) => Err("origin must be an absolute path or a network address"),
        };
        match (command, origin, worktrees, logs, profile) {
            (Some(args), Ok(origin), Some(worktrees), Some(logs), Ok(profile)) => Ok(Self {
                origin,
                worktrees,
                logs,
                profile,
                command: args.iter().map(|arg| fill(arg, kit)).collect(),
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

    fn spawn(
        &self,
        epoch: &Id,
        lane: &str,
        card: &str,
        launch: &Id,
        clone: &Path,
    ) -> Result<(), Error> {
        fs::create_dir_all(self.worktrees).map_err(|e| Error::io(self.worktrees, e))?;
        let mut git = git::command(self.worktrees);
        let failed = |why| Error::Tool {
            command: format!("git clone into {}", clone.display()),
            why,
        };
        let output = git
            // Ctrl-C on the loop must let a confirmed start finish cloning.
            .process_group(0)
            // Use Git's transport for local paths too, so attempts share no objects on disk.
            .args(["clone", "--no-local", "--"])
            .arg(self.origin)
            .arg(clone)
            .output()
            .map_err(|e| failed(e.to_string()))?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr);
            return Err(failed(format!("{}: {}", output.status, why.trim())));
        }
        fs::create_dir_all(self.logs).map_err(|e| Error::io(self.logs, e))?;
        let log_path = self.logs.join(format!("{launch}.log"));
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .map_err(|e| Error::io(&log_path, e))?;
        let stderr = log.try_clone().map_err(|e| Error::io(&log_path, e))?;
        let cm =
            std::env::current_exe().map_err(|e| Error::Input(format!("cannot find cm: {e}")))?;
        let tokens = tokens::root()?;
        let tokens = std::path::absolute(&tokens).map_err(|e| Error::io(&tokens, e))?;
        let mut command = tokio::process::Command::new(cm);
        command.args(["--epoch", epoch.as_str(), "work"]);
        if self.direct {
            command.arg("--direct");
        }
        command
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
            .current_dir(clone)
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
        // Dropping Tokio's child handle leaves the process running and lets the runtime
        // reap it if it exits while the loop is still alive. No task waits for a worker.
        drop(command.spawn().map_err(|e| Error::Tool {
            command: "cm work".to_owned(),
            why: e.to_string(),
        })?);
        Ok(())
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

fn fill(arg: &str, kit: &types::KitRow) -> String {
    let mut filled = String::with_capacity(arg.len());
    for part in arg.split_inclusive('}') {
        if let Some(prefix) = part.strip_suffix("{model}") {
            filled.push_str(prefix);
            filled.push_str(&kit.model);
        } else if let Some(prefix) = part.strip_suffix("{effort}") {
            filled.push_str(prefix);
            filled.push_str(&kit.effort);
        } else {
            filled.push_str(part);
        }
    }
    filled
}

async fn start(
    ctx: &Ctx,
    epoch: &Id,
    lane: &str,
    card: &str,
    launch: &Id,
    ready: &Ready<'_>,
    authorize: impl FnOnce() -> bool,
) -> Result<(), Error> {
    let body = types::StartBody {
        launch: launch.to_string(),
    };
    let mut authorize = Some(authorize);
    let started = api::patiently(|| {
        let run = with(epoch, "run")?;
        let body = &body;
        let authorize = authorize.take();
        Ok(async move {
            // Client setup reads the token and can cross the boundary. Authorize
            // the first send here, then retry that same start even past expiry.
            if let Some(authorize) = authorize
                && !authorize()
            {
                return Ok(None);
            }
            call!(run, record_start, epoch.as_str(), lane, body).map(Some)
        })
    })
    .await?;
    let Some(started) = started else {
        return Ok(());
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
    let clone = ready.worktrees.join(launch.as_str());
    let clone = std::path::absolute(&clone).map_err(|e| Error::io(&clone, e))?;
    ready.spawn(epoch, lane, card, launch, &clone)?;
    let profile = ready.profile.as_ref().map(|profile| profile.name);
    let clone = clone.display().to_string();
    ctx.show(
        &serde_json::json!({"lane": lane, "launch": launch, "card": card, "profile": profile, "clone": clone}),
        || format!("lane={lane} launch={launch} card={card} profile={} clone={clone}", profile.unwrap_or("-")),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_target_is_retained_until_claim_timeout_or_store_restore() {
        use serde_json::json;

        let now = CLAIM * 2;
        let row = types::LaneDemand {
            lane: "build".to_owned(),
            claimable: vec!["first".to_owned(), "target".to_owned(), "next".to_owned()],
            capacity_left: Some(3),
            starts_pending: 0,
            starts_unclaimed: 0,
        };
        let recorded_at = now - CLAIM + 1;
        let start = |seq, launch| {
            json!({"seq": seq, "at": recorded_at,
            "actor": "run", "verb": "start", "lane": "build", "launch": launch})
        };
        let entries = [start(1, "local"), start(2, "manual")];
        for condition in ["claim", "timeout", "restore"] {
            let mut launches = Launches {
                lineage: "original".to_owned(),
                ..Launches::default()
            };
            launches.pending.insert(
                "local".to_owned(),
                Launch {
                    lane: "BUILD".to_owned(),
                    card: "Target".to_owned(),
                    at: recorded_at - 2,
                },
            );
            let mut events: types::Events = serde_json::from_value(
                json!({"lineage": "original", "page": "all", "entries": entries}),
            )
            .unwrap();
            let history = History::read(&events.entries);
            launches.observe(&events, &history, now);
            let decision = launches.decide(&row, now, Some((&history, &events)));
            assert_eq!(decision.in_flight, BTreeSet::from(["first", "target"]));
            assert_eq!(decision.cards, ["next"]);

            let mut then = now;
            match condition {
                "claim" => events.entries.push(
                    serde_json::from_value(json!({
                        "seq": 3, "at": now, "actor": "worker", "verb": "claim",
                        "event": {"verb": "claim", "lane": "build", "launch": "LOCAL"},
                        "receipt": {"kind": "claimed", "card": "target", "generation": 1}
                    }))
                    .unwrap(),
                ),
                "timeout" => then += 1,
                "restore" => {
                    events.lineage = "restored".to_owned();
                    events.entries.clear();
                }
                _ => unreachable!(),
            }
            let history = History::read(&events.entries);
            launches.observe(&events, &history, then);
            let decision = launches.decide(&row, then, Some((&history, &events)));
            assert!(!decision.in_flight.contains("target"), "{condition}");
            assert!(decision.cards.contains(&"target"), "{condition}");
        }
    }

    #[test]
    fn a_claimable_ship_card_without_a_hold_is_due_after_a_day() {
        let lanes = [
            types::LaneDemand {
                lane: "ship".to_owned(),
                claimable: vec!["gate-1".to_owned()],
                capacity_left: Some(1),
                starts_pending: 0,
                starts_unclaimed: 0,
            },
            types::LaneDemand {
                lane: "owner".to_owned(),
                claimable: vec!["manual".to_owned()],
                capacity_left: None,
                starts_pending: 0,
                starts_unclaimed: 0,
            },
        ];
        let launches = Launches::default();
        let decisions = launches.decisions(&lanes, 0, None);
        let mut waits = Waits::default();
        let start = Instant::now();
        let mut sample = |elapsed| {
            waits.observe(
                decisions.iter().flat_map(Decisions::waiting),
                None,
                start + Duration::from_secs(elapsed),
                elapsed,
                |line| panic!("unexpected hold: {line}"),
            )
        };
        assert!(sample(0).is_empty());
        assert!(sample(super::super::AGE).is_empty());
        assert_eq!(sample(super::super::AGE + 1), [("ship", "gate-1", 0)]);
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
            "ceiling = 0",
            "ceiling = true",
            "ceiling = \"2\"",
            "ceiling = 2\nceiling = 3",
        ] {
            let text = format!("[lanes.\"one.build\"]\n{line}\n[lanes.two]\nceiling = 4\n");
            let settings = parse_settings(text).unwrap_or_else(|error| panic!("{line}: {error}"));
            assert!(settings.ceiling("ONE.build").is_err(), "{line}");
            assert_eq!(settings.ceiling("two").unwrap().get(), 4, "{line}");
            assert_eq!(settings.ceiling("default").unwrap().get(), 6, "{line}");
        }
        for text in [
            "lanes.one.ceiling =\n[lanes.two]\nceiling = 4\n",
            "[lanes]\none.ceiling =\n[lanes.two]\nceiling = 4\n",
            "[lanes]\none.ceiling: 2\n[lanes.two]\nceiling = 4\n",
        ] {
            let settings = parse_settings(text.to_owned()).unwrap();
            assert!(settings.ceiling("one").is_err());
            assert_eq!(settings.ceiling("two").unwrap().get(), 4);
        }
        assert!(parse_settings("[lanes.one]\nceiling_extra: 2".to_owned()).is_err());
    }
}
