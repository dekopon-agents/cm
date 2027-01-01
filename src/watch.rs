//! The operator's watch. A poll observes all the current conditions, but only the one
//! printed is remembered as said. A failed read is no evidence that a condition cleared.

use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::{Instant, sleep_until};

use crate::Ctx;
use crate::api::{self, types::StateWord};
use crate::error::Error;
use crate::id::{Id, same};
use crate::lanes::DISPUTES;
use crate::plan::{call, view, with};
use crate::run::{
    Account, SHIP, Status, Stuck,
    blocked::{Start, Step},
    stamp,
};
use crate::{setup, tokens};

#[derive(clap::Args)]
pub(crate) struct Args {
    /// A local runner's settings file. Repeat for each loop. An eligible start,
    /// check or ship step stuck for --stale seconds wakes once with kind=blocked,
    /// card, lane, step, first observation in UTC, reason and (for forge work)
    /// expected head.
    /// Pending CI, machine, manual merge and queue waits do not count.
    #[arg(long = "loop", value_name = "SETTINGS")]
    loops: Vec<PathBuf>,
    /// Append ships, routine work on disputes and heartbeats here.
    #[arg(long, value_name = "FILE")]
    log: Option<PathBuf>,
    /// How long to give an unattended yield, in seconds.
    #[arg(long, default_value_t = 1800)]
    yield_grace: u64,
    /// How long a loop may go without a successful demand read, in seconds. A loop that waits
    /// for a motorcade reads none, and counts from when it last said so, each minute.
    #[arg(long, default_value_t = 900)]
    stale: u64,
    /// Seconds between log heartbeats.
    #[arg(long, default_value_t = 10800)]
    heartbeat: u64,
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Cause {
    Yield {
        card: String,
        opened: Option<u64>,
    },
    Owner {
        card: String,
    },
    Stale {
        settings: PathBuf,
        demand_at: Option<u64>,
    },
    SpendLimit {
        settings: PathBuf,
        reset: u64,
    },
    SignedOut {
        settings: PathBuf,
        account: String,
        action: String,
    },
    Remint {
        settings: PathBuf,
        reason: String,
    },
    SetupHold {
        settings: PathBuf,
        lane: String,
        reason: String,
    },
    GaugeUnread {
        settings: PathBuf,
        account: String,
    },
    Release {
        settings: PathBuf,
        #[serde(flatten)]
        stuck: Stuck,
    },
    Blocked {
        lineage: String,
        card: String,
        lane: String,
        generation: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        launch: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        expected_head: Option<String>,
        step: Step,
        since: String,
        reason: String,
    },
    ApiDown,
}

#[derive(Serialize)]
struct Wake<'a> {
    epoch: &'a Id,
    #[serde(flatten)]
    cause: Cause,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    epochs: BTreeMap<String, Epoch>,
    heartbeat: Option<u64>,
    api: Api,
    #[serde(default)]
    reported_outage: BTreeSet<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Epoch {
    #[serde(alias = "cards")]
    reported: Vec<Cause>,
    loops: BTreeMap<PathBuf, Vec<Cause>>,
    // Loops with different settings can see the same launch in registered logs.
    #[serde(default)]
    blocked: Vec<Cause>,
    noted: BTreeSet<String>,
    #[serde(default)]
    filings: BTreeMap<String, Filing>,
    live: BTreeSet<String>,
    read_to: Option<(String, u64)>,
}

#[derive(Serialize, Deserialize)]
enum Filing {
    Owner,
    Routine(String),
}

impl Filing {
    fn of(shown: &api::types::CardView) -> Self {
        if matches!(shown.detail.role, api::types::RoleView::WorkView(_))
            && let Some(by) = shown.history.first().map(|row| &row.actor)
            && (same(by, "triage") || same(by, "plan"))
        {
            Self::Routine(by.clone())
        } else {
            Self::Owner
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
enum Api {
    #[default]
    Up,
    Failing(Vec<String>),
    Down,
}

impl Api {
    /// Count repeated failures too. Only the fifth read returns the set of epochs.
    fn failed(&mut self, epoch: String) -> Option<BTreeSet<String>> {
        let mut streak = match self {
            Self::Up => Vec::new(),
            Self::Failing(streak) => std::mem::take(streak),
            Self::Down => return None,
        };
        streak.push(epoch);
        if streak.len() < 5 {
            *self = Self::Failing(streak);
            None
        } else {
            *self = Self::Down;
            Some(streak.into_iter().collect())
        }
    }
}

fn first_new(said: &mut Vec<Cause>, active: Vec<Cause>) -> Option<Cause> {
    said.retain(|cause| active.contains(cause));
    let first = active.into_iter().find(|cause| !said.contains(cause))?;
    said.push(first.clone());
    Some(first)
}

struct Local {
    settings: PathBuf,
    status: Status,
}

impl Local {
    fn read(settings: &Path) -> Result<Self, Error> {
        let path = Status::path(settings);
        let (_, status) = setup::read(&path)?.ok_or_else(|| {
            Error::Input(format!(
                "{} is missing. Has the loop run a pass?",
                path.display()
            ))
        })?;
        Ok(Self {
            settings: std::path::absolute(settings).map_err(|e| Error::io(settings, e))?,
            status,
        })
    }

    fn active(&self, stale: u64) -> Result<Vec<Cause>, Error> {
        let mut active = Vec::new();
        let settings = &self.settings;
        let status = &self.status;
        // A loop that waits for a motorcade reads no demand, and says each minute that it waits.
        let heard = status.demand_at.max(status.waiting_at);
        if tokens::now().saturating_sub(heard.unwrap_or(status.since)) > stale {
            active.push(Cause::Stale {
                settings: settings.clone(),
                demand_at: status.demand_at,
            });
        }
        if let Some(reset) = status.held_since_reset {
            active.push(Cause::SpendLimit {
                settings: settings.clone(),
                reset,
            });
        }
        for account in &status.signed_out {
            let login = Account::parse(account).map_err(|why| Error::Input(why.to_string()))?;
            active.push(Cause::SignedOut {
                settings: settings.clone(),
                action: login.signed_out(),
                account: account.clone(),
            });
        }
        for reason in &status.remint {
            active.push(Cause::Remint {
                settings: settings.clone(),
                reason: reason.clone(),
            });
        }
        for (lane, reason) in &status.setup_holds {
            active.push(Cause::SetupHold {
                settings: settings.clone(),
                lane: lane.clone(),
                reason: reason.clone(),
            });
        }
        for account in &status.unread {
            active.push(Cause::GaugeUnread {
                settings: settings.clone(),
                account: account.clone(),
            });
        }
        for stuck in &status.releases.stuck {
            active.push(Cause::Release {
                settings: settings.clone(),
                stuck: stuck.clone(),
            });
        }
        Ok(active)
    }

    fn blocked(loops: &[&Self], stale: u64) -> Result<Vec<Cause>, Error> {
        let now = crate::run::blocked::now();
        let mut active = Vec::new();
        // Two loops can select the same card on different passes. Keep
        // the first opportunity regardless of the order of --loop paths.
        let mut starts = Vec::<&Start>::new();
        for start in loops.iter().flat_map(|l| &l.status.blocked_starts) {
            if let Some(first) = starts.iter_mut().find(|s| s.same_attempt(start)) {
                if start.since < first.since {
                    *first = start;
                }
            } else {
                starts.push(start);
            }
        }
        for start in starts {
            if now.saturating_sub(start.since) >= stale {
                active.push(Cause::Blocked {
                    lineage: start.lineage.clone(),
                    card: start.card.clone(),
                    lane: start.lane.clone(),
                    generation: start.generation,
                    launch: None,
                    expected_head: None,
                    step: Step::Start,
                    since: stamp(start.since),
                    reason: Step::Start.reason().to_owned(),
                });
            }
        }
        for ship in loops.iter().flat_map(|l| &l.status.ship_workers) {
            if let Some(progress) = ship.blocked()?
                && now.saturating_sub(progress.since) >= stale
            {
                active.push(Cause::Blocked {
                    lineage: ship.lineage.clone(),
                    card: ship.card.clone(),
                    lane: SHIP.to_owned(),
                    generation: ship.generation,
                    launch: Some(ship.launch.clone()),
                    expected_head: Some(progress.expected_head),
                    step: progress.step,
                    since: stamp(progress.since),
                    reason: progress.step.reason().to_owned(),
                });
            }
        }
        Ok(active)
    }
}

/// Test binaries can exercise several polls without waiting minutes.
pub(crate) fn interval() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("CM_WATCH_POLL_MS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(60)
}

impl Args {
    pub async fn run(&self, ctx: &Ctx, mut epochs: Vec<Id>) -> Result<(), Error> {
        if epochs.is_empty() {
            epochs = tokens::readable()?;
        }
        let mut names = BTreeSet::new();
        epochs.retain(|e| names.insert(e.as_str().to_ascii_lowercase()));
        if epochs.is_empty() {
            return Err(Error::Input("no epoch has a read token".into()));
        }
        let root = tokens::root()?;
        let path = root
            .canonicalize()
            .map_err(|e| Error::io(&root, e))?
            .with_added_extension("watch.json");
        let mut state = setup::read::<State>(&path)?
            .map(|(_, s)| s)
            .unwrap_or_default();
        loop {
            let next = Instant::now() + interval();
            let loops = self
                .loops
                .iter()
                .map(|p| Local::read(p))
                .collect::<Result<Vec<_>, _>>()?;
            for epoch in &epochs {
                let local: Vec<_> = loops.iter().filter(|l| l.status.epoch == *epoch).collect();
                if let Some(wake) = self.poll(epoch, &mut state, &local).await? {
                    setup::write(&path, &state)?;
                    return ctx.answer(&wake);
                }
            }
            self.wait(&path, &mut state, &epochs, next).await?;
        }
    }

    /// Short heartbeats don't change the API polling interval.
    async fn wait(
        &self,
        path: &Path,
        state: &mut State,
        epochs: &[Id],
        next: Instant,
    ) -> Result<(), Error> {
        loop {
            let now = tokens::now();
            let elapsed = now.saturating_sub(*state.heartbeat.get_or_insert(now));
            let mut left = self.heartbeat.saturating_sub(elapsed);
            if self.log.is_some() && left == 0 {
                self.log(format!(
                    "heartbeat watching {}",
                    epochs.iter().map(Id::as_str).collect::<Vec<_>>().join(" ")
                ))?;
                state.heartbeat = Some(now);
                left = self.heartbeat;
            }
            setup::write(path, state)?;
            let until = next.saturating_duration_since(Instant::now());
            if self.log.is_none() || left == 0 || Duration::from_secs(left) >= until {
                sleep_until(next).await;
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(left)).await;
        }
    }

    fn log(&self, message: String) -> Result<(), Error> {
        if let Some(path) = &self.log {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|e| Error::io(path, e))?;
            writeln!(file, "{} {message}", tokens::now()).map_err(|e| Error::io(path, e))?;
        }
        Ok(())
    }

    async fn poll<'a>(
        &self,
        epoch: &'a Id,
        state: &mut State,
        loops: &[&Local],
    ) -> Result<Option<Wake<'a>>, Error> {
        let wake = |cause| Wake {
            epoch,
            cause,
            error: None,
        };
        let name = epoch.as_str().to_ascii_lowercase();
        let seen = state.epochs.entry(name.clone()).or_default();
        let mut read = Read::default();
        match self
            .read(epoch, seen, loops, &mut read, &mut state.api)
            .await
        {
            Ok(()) => {
                // Only a complete poll of a participant retires the reported outage.
                if state.reported_outage.contains(&name) {
                    state.reported_outage.clear();
                }
                for line in read.log {
                    self.log(format!("{epoch} {line}"))?;
                }
                seen.noted = read.noted;
                if self.log.is_some() {
                    seen.live = read.live;
                    seen.read_to = read.read_to;
                }
                if let Some(cause) = first_new(&mut seen.reported, read.cards) {
                    return Ok(Some(wake(cause)));
                }
            }
            Err(error @ (Error::Io { .. } | Error::Input(_) | Error::Address { .. })) => {
                return Err(error);
            }
            Err(error) => {
                tracing::debug!(%epoch, %error, "watch read failed");
                if let Some(epochs) = state.api.failed(name)
                    && state.reported_outage.is_empty()
                {
                    state.reported_outage = epochs;
                    return Ok(Some(Wake {
                        error: Some(error.to_string().lines().collect::<Vec<_>>().join(" ")),
                        ..wake(Cause::ApiDown)
                    }));
                }
                // An error later in the poll (for example, reading a ship) cannot
                // hide a decision already found, or clear an earlier notice.
                if let Some(cause) = read.cards.into_iter().find(|c| !seen.reported.contains(c)) {
                    seen.reported.push(cause.clone());
                    return Ok(Some(wake(cause)));
                }
            }
        }
        for local in loops {
            let said = seen.loops.entry(local.settings.clone()).or_default();
            if let Some(cause) = first_new(said, local.active(self.stale)?) {
                return Ok(Some(wake(cause)));
            }
        }
        if !loops.is_empty() {
            let active = Local::blocked(loops, self.stale)?;
            return Ok(first_new(&mut seen.blocked, active).map(wake));
        }
        Ok(None)
    }

    async fn read(
        &self,
        epoch: &Id,
        seen: &mut Epoch,
        loops: &[&Local],
        read: &mut Read,
        api: &mut Api,
    ) -> Result<(), Error> {
        let name = epoch.as_str();
        // Read the board first so a newly opened round cap can't slip past the yield rule.
        let board = call!(with(epoch, "read")?, get_board, name, None)?;
        // Every poll stops at its first failed call. The first success therefore
        // breaks any streak, even if a later call in this poll fails.
        *api = Api::Up;
        // A filing survives claims and moves. The board alone tells us when to forget it,
        // even if a later read fails and we must keep the previous notices.
        read.live = board.cards.iter().map(|line| line.card.clone()).collect();
        seen.filings.retain(|card, _| read.live.contains(card));
        let listed = call!(with(epoch, "read")?, list_yields, name)?;
        for line in &listed.yields {
            if line.age.is_some_and(|age| age > self.yield_grace)
                && !loops.iter().any(|l| {
                    l.status
                        .running
                        .iter()
                        .any(|r| same(&r.card, &line.card) && r.opened == line.opened)
                })
            {
                read.cards.push(Cause::Yield {
                    card: line.card.clone(),
                    opened: line.opened,
                });
            }
        }
        for line in &board.cards {
            if seen.noted.contains(&line.card) {
                read.noted.insert(line.card.clone());
                continue;
            }
            if line.state != StateWord::Planned
                || !same(&line.lane, DISPUTES)
                || listed.yields.iter().any(|y| same(&line.card, &y.card))
            {
                continue;
            }
            let filing = match seen.filings.entry(line.card.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let card = line.card.parse().map_err(Error::Input)?;
                    let shown = view(epoch, &card).await?;
                    let filing = entry.insert(Filing::of(&shown));
                    // The card may have moved since the board read.
                    if shown.line.state != StateWord::Planned || !same(&shown.line.lane, DISPUTES) {
                        continue;
                    }
                    filing
                }
            };
            match filing {
                Filing::Routine(by) if self.log.is_some() => {
                    read.noted.insert(line.card.clone());
                    read.log
                        .push(format!("work on {DISPUTES}: {} filed by {by}", line.card));
                }
                Filing::Routine(_) => {}
                Filing::Owner => read.cards.push(Cause::Owner {
                    card: line.card.clone(),
                }),
            }
        }
        if self.log.is_some() {
            read.ships(epoch, seen).await?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Read {
    cards: Vec<Cause>,
    noted: BTreeSet<String>,
    live: BTreeSet<String>,
    read_to: Option<(String, u64)>,
    log: Vec<String>,
}

impl Read {
    /// A card that left the live board may have shipped or been cancelled. Include cards
    /// opened between polls too. The first page establishes a baseline, as does a restore.
    async fn ships(&mut self, epoch: &Id, seen: &Epoch) -> Result<(), Error> {
        let (lineage, after) = seen
            .read_to
            .as_ref()
            .map_or((None, None), |(l, n)| (Some(l.as_str()), Some(*n)));
        let events = call!(
            with(epoch, "read")?,
            list_events,
            epoch.as_str(),
            after,
            lineage,
            None
        )?;
        let last = events.entries.iter().map(|e| e.seq).max();
        let same_history = lineage == Some(&events.lineage);
        self.read_to = Some((
            events.lineage,
            last.or(after.filter(|_| same_history)).unwrap_or(0),
        ));
        if same_history {
            let mut previous = seen.live.clone();
            previous.extend(events.entries.into_iter().flat_map(|e| e.opened));
            previous.retain(|card| !self.live.contains(card));
            for card in previous {
                let shown = view(epoch, &card.parse().map_err(Error::Input)?).await?;
                match shown.line.state {
                    StateWord::Shipped => self.log.push(format!("shipped {card}")),
                    StateWord::Cancelled => {}
                    _ => {
                        self.live.insert(card);
                    }
                }
            }
        }
        Ok(())
    }
}
