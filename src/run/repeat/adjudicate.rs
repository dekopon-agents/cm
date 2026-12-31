//! The adjudication duty. For each yield `cm yields` lists, the loop starts one fresh model
//! session: it holds tokens minted for it alone, an `adjudicate` token for the epoch and a
//! `read` token, is handed the `cm-adjudicator` skill as read and the yield's packet, and
//! ends after one `cm decide` or `cm escalate`. A start whose session has ended with its
//! yield still listed is a stall; after `[run] adjudicate_tries` of them the loop escalates
//! the yield itself, naming the stalled starts. The runner takes no other move and reads no
//! rule of its own into the menu: what to escalate is the session's, by the skill.
//!
//! Each start leaves `<launch>.log` in `adjudicate/logs`, locked by its worker for as long as it runs,
//! and `<launch>.yield.json` beside it, naming the yield and its epoch. A restarted loop
//! checks those logs and the usage refusals before counting stalls. A pass holds
//! `adjudicate.lock` there from reading them to writing its own, so
//! two loops sharing the folder never both start a session for one yield, or both take the
//! last start the hourly ceiling leaves.

pub(super) mod preceptor;

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::setup::LogLock;
use super::super::wait::Running;
use super::super::{RUN_WORKER_LAUNCH, stamp};
use super::{
    Config, Folders, Pass, Permission, Provider, Refusals, Stop, Watch, detach, note,
    worker_command,
};
use crate::Ctx;
use crate::adjudicate::{self, Built, why};
use crate::api::{self, types};
use crate::error::Error;
use crate::file_lock::FileLock;
use crate::harness::{self, Ends, Ran};
use crate::id::{Id, same};
use crate::lanes;
use crate::permissions::{self, Line};
use crate::plan::{call, with};
use crate::spend::{self, Kit};
use crate::telemetry::{self, Launch, Span};
use crate::tokens::{self, Slot};
use crate::worktree::PACKET;
use serde::{Deserialize, Serialize};

/// The name the duty's logs, holds, telemetry and spend records go under.
const ADJUDICATE: &str = "adjudicate";

#[derive(Clone, Copy)]
pub(super) enum SessionKind {
    Adjudicator,
    Preceptor,
}

impl SessionKind {
    pub(super) const ALL: [Self; 2] = [Self::Adjudicator, Self::Preceptor];

    pub(super) fn stage(self) -> &'static str {
        match self {
            Self::Adjudicator => ADJUDICATE,
            Self::Preceptor => preceptor::STAGE,
        }
    }
}

/// The lock a pass holds over the logs while it reads and writes start records.
const PASS_LOCK: &str = "adjudicate.lock";

/// How long a session may run before its harness is stopped: an hour. Its tokens end when
/// the harness's grace after that does.
const SESSION: u64 = 60 * 60;
const SESSION_WITH_GRACE: u64 = SESSION + harness::LEFT;

const HOUR: u64 = 60 * 60;

/// How many starts in a row may end without a move before the loop escalates the yield.
pub(super) const DEFAULT_TRIES: usize = 2;

/// `[adjudicate]` in the runner settings: where the skill is, and for each epoch that starts
/// adjudicators, the harness and model.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Table {
    skill: Option<PathBuf>,
    /// Retired, and refused by [`Table::retired`], as is the next.
    logs: Option<toml::Value>,
    sessions: Option<toml::Value>,
    #[serde(default)]
    pub(super) epochs: BTreeMap<String, EpochKit>,
}

impl Table {
    /// The epoch's kit, under the name the settings give the epoch.
    pub(super) fn kit(&self, epoch: &Id) -> Option<(&String, &EpochKit)> {
        self.epochs
            .iter()
            .find(|(name, _)| same(name, epoch.as_str()))
    }
}

/// `[adjudicate.epochs.<epoch>]`: as a model lane's kit.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct EpochKit {
    pub(super) harness: String,
    model: String,
    effort: String,
    /// Retired, and refused by [`Table::retired`].
    profile: Option<toml::Value>,
    pub(super) profiles: Option<toml::Value>,
}

impl Table {
    /// Adds each key an earlier cm read here to the lines to change.
    pub(super) fn retired(&self, folders: &mut Vec<String>, profiles: &mut Vec<String>) {
        note(folders, "[adjudicate]", "logs", &self.logs);
        note(folders, "[adjudicate]", "sessions", &self.sessions);
        for (epoch, kit) in &self.epochs {
            let table = format!("[adjudicate.epochs.{epoch}]");
            note(profiles, &table, "profile", &kit.profile);
        }
    }
}

/// The duty as this pass's settings give it for the epoch.
pub(super) struct Duty<'a> {
    skill: PathBuf,
    logs: PathBuf,
    sessions: PathBuf,
    /// The kit with its price, as a spend record keeps it.
    priced: Kit,
    command: Line,
    /// The lane table, which the command's `{permissions}` go by.
    lanes: &'a Path,
    provider: Provider,
    tries: usize,
    ceiling: usize,
}

impl<'a> Duty<'a> {
    /// None when the settings start no adjudicators for `epoch`; every problem together
    /// when they start some but say too little to.
    fn read(config: &'a Config, epoch: &Id) -> Option<Result<Self, String>> {
        let table = config.runner.adjudicate.as_ref()?;
        let (name, kit) = table.kit(epoch)?;
        Some(Self::reader(
            config,
            ADJUDICATE,
            &format!("adjudicate.epochs.{name}"),
            table
                .skill
                .as_deref()
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| "no skill in [adjudicate]".to_owned()),
            (&kit.harness, &kit.model, &kit.effort),
        ))
    }

    fn reader(
        config: &'a Config,
        stage: &str,
        section: &str,
        file: Result<&Path, String>,
        (harness, model, effort): (&str, &str, &str),
    ) -> Result<Self, String> {
        let skill = file.and_then(|skill| {
            std::path::absolute(skill).map_err(|e| format!("skill {}: {e}", skill.display()))
        });
        let command = config
            .runner
            .command(harness, model, effort, &config.permissions)
            .map_err(|why| why.to_string());
        let provider = Provider::of(harness);
        // An alias is to be replaced, so its missing price is not worth a word.
        let price = lanes::alias(harness, model)
            .or_else(|| config.runner.unpriced(model))
            .map_or(Ok(()), |why| Err(format!("[{section}]: {why}")));
        match (skill, command, provider, price) {
            (Ok(skill), Ok(command), Ok(provider), Ok(())) => Ok(Self {
                skill,
                logs: config.folders.reader_logs(stage),
                sessions: config.folders.reader_sessions(stage),
                priced: config.runner.kit(harness, model, effort),
                command,
                lanes: &config.lanes,
                provider,
                tries: config.runner.run.adjudicate_tries,
                ceiling: config.runner.run.ceiling,
            }),
            (skill, command, provider, model) => Err([skill.err(), command.err(), model.err()]
                .into_iter()
                .flatten()
                .chain(provider.err())
                .collect::<Vec<_>>()
                .join(", ")),
        }
    }
}

/// Why these settings start no adjudicator for `epoch`, if they mean to.
pub(super) fn refused(config: &Config, epoch: &Id) -> Option<String> {
    let problems = Duty::read(config, epoch)?.err()?;
    Some(format!("adjudicate: {problems}"))
}

/// What a start's `<launch>.yield.json` keeps: the yield it was started for, by its epoch,
/// card and the write that opened it, and when.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    epoch: String,
    card: String,
    opened: Option<u64>,
    at: u64,
}

impl Record {
    fn new(epoch: &Id, card: &str, opened: Option<u64>, at: u64) -> Self {
        Self {
            epoch: epoch.as_str().to_owned(),
            card: card.to_owned(),
            opened,
            at,
        }
    }

    fn read(path: &Path) -> Result<Self, Error> {
        let text = fs::read(path).map_err(|e| Error::io(path, e))?;
        serde_json::from_slice(&text).map_err(|e| Error::Input(format!("{}: {e}", path.display())))
    }

    fn of(&self, epoch: &Id, line: &types::YieldLine) -> bool {
        same(&self.epoch, epoch.as_str())
            && same(&self.card, &line.card)
            && self.opened == line.opened
    }
}

/// A start the logs hold, and whether its worker still holds its log.
struct Started {
    launch: String,
    record: Record,
    written: std::time::SystemTime,
    running: bool,
}

const RECORD: &str = ".yield.json";

/// Loops sharing adjudication logs count the same stalls, even though each
/// loop applies account holds only for its own launches.
fn exemption(logs: &Path, launch: &str) -> PathBuf {
    logs.join(format!("{launch}.refused"))
}

/// Every start the logs hold. Read before the yields are, so a session that ended before
/// the read and left its yield listed made no move.
fn starts(logs: &Path) -> Result<Vec<Started>, Error> {
    let entries = match fs::read_dir(logs) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Error::io(logs, error)),
    };
    let mut starts = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| Error::io(logs, e))?.path();
        let Some(launch) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(RECORD))
        else {
            continue;
        };
        let Some((written, record)) = crate::setup::read(&path)? else {
            continue;
        };
        let log = logs.join(format!("{launch}.log"));
        starts.push(Started {
            launch: launch.to_owned(),
            record,
            written,
            running: locked(&log)?,
        });
    }
    // Two short sessions can start in the same second.
    starts.sort_by_key(|start| (start.record.at, start.written));
    Ok(starts)
}

/// Whether a worker holds the log: its worker locks it before it starts and holds it until it
/// exits. A start with no log never ran.
fn locked(log: &Path) -> Result<bool, Error> {
    match LogLock::Shared.take(log) {
        Ok(lock) => Ok(lock.is_none()),
        Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The card of a launch recorded here whose session has ended, and its log's lock.
pub(super) fn ended(folders: &Folders, launch: &str) -> Result<Option<(String, FileLock)>, Error> {
    // It comes from a process's environment, and becomes a path component.
    let launch: Id = launch.parse().map_err(Error::Input)?;
    for kind in SessionKind::ALL {
        let logs = folders.reader_logs(kind.stage());
        let ended = Record::read(&logs.join(format!("{launch}{RECORD}"))).and_then(|record| {
            let lock = LogLock::Exclusive.take(&super::log_path(&logs, &launch))?;
            Ok(lock.map(|lock| (record.card, lock)))
        });
        match ended {
            Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => continue,
            ended => return ended,
        }
    }
    Ok(None)
}

/// Only a recorded launch can own a session. Its name becomes a path component.
pub(super) fn sessions(
    folders: &Folders,
    stage: &str,
    epoch: &Id,
) -> Result<Vec<(PathBuf, PathBuf, String)>, Error> {
    let (logs, root) = (folders.reader_logs(stage), folders.reader_sessions(stage));
    let mut sessions = Vec::new();
    for start in starts(&logs)? {
        if !start.running && same(&start.record.epoch, epoch.as_str()) {
            let launch = start.launch.parse::<Id>().map_err(Error::Input)?;
            sessions.push((
                root.join(launch.as_str()),
                super::log_path(&logs, &launch),
                start.record.card,
            ));
        }
    }
    Ok(sessions)
}

/// A yield with no session running, and its starts that stalled.
struct Due {
    line: types::YieldLine,
    stalled: Vec<String>,
}

/// Yields still due. Admission waits until each session is about to start.
pub(in crate::run) struct Sessions<'a> {
    duty: Duty<'a>,
    /// When each start the logs hold was made.
    starts: Vec<u64>,
    due: Vec<Due>,
    /// Held until every record the pass writes is there.
    _pass: FileLock,
}

/// The starts that still hold a slot of the hourly ceiling.
fn recent(starts: &[u64], now: u64) -> impl Iterator<Item = u64> {
    let recent = move |at: &u64| now.saturating_sub(*at) < HOUR;
    starts.iter().copied().filter(recent)
}

impl<'p> Pass<'p> {
    /// Reads the duty's yields, using its own settings:
    /// none for this epoch, and there is nothing to do.
    pub(in crate::run) async fn sessions(&mut self, epoch: &Id) -> Option<Sessions<'p>> {
        let Ok(config) = self.config else {
            return None;
        };
        let duty = match Duty::read(config, epoch) {
            None => {
                self.notices.status.running.clear();
                self.notices.adjudication(None);
                return None;
            }
            Some(Err(problems)) => {
                self.notices
                    .adjudication(Some(format!("settings: {problems}")));
                return None;
            }
            Some(Ok(duty)) => duty,
        };
        self.sessions_with(epoch, duty)
            .await
            .unwrap_or_else(|error| {
                tracing::info!("cm run: {ADJUDICATE}: {error}");
                None
            })
    }

    async fn sessions_with(
        &mut self,
        epoch: &Id,
        duty: Duty<'p>,
    ) -> Result<Option<Sessions<'p>>, Error> {
        let Some(lock) = super::named::hold_pass(&duty.logs, PASS_LOCK)? else {
            tracing::debug!("cm run: {ADJUDICATE}: another loop's pass holds the logs");
            return Ok(None);
        };
        let started = starts(&duty.logs)?;
        self.notices.status.running = started
            .iter()
            .filter(|s| s.running && same(&s.record.epoch, epoch.as_str()))
            .map(|s| Running {
                card: s.record.card.clone(),
                opened: s.record.opened,
            })
            .collect();
        let listed = call!(with(epoch, "read")?, list_yields, epoch.as_str())?;
        let mut due = Vec::new();
        for line in listed.yields {
            let mine = started.iter().filter(|s| s.record.of(epoch, &line));
            if mine.clone().any(|start| start.running) {
                continue;
            }
            // Refused starts still count toward the hourly ceiling. Only stalls
            // on this yield enter the escalation and its evidence.
            let mut stalled = Vec::new();
            for start in mine {
                let marker = exemption(&duty.logs, &start.launch);
                if !marker.try_exists().map_err(|e| Error::io(&marker, e))? {
                    stalled.push(start.launch.clone());
                }
            }
            due.push(Due { line, stalled });
        }
        let starts: Vec<u64> = started.iter().map(|start| start.record.at).collect();
        Ok(Some(Sessions {
            duty,
            starts,
            due,
            _pass: lock,
        }))
    }

    async fn reader_permission(
        &mut self,
        epoch: &Id,
        duty: &Duty<'_>,
        starts: &[u64],
    ) -> Result<Permission, Option<String>> {
        if self.spend_held() || self.halted().await {
            return Err(None);
        }
        let now = tokens::now();
        if recent(starts, now).count() >= duty.ceiling {
            return Err(Some(match duty.ceiling {
                0 => "run.ceiling = 0 pauses starts".to_owned(),
                limit => {
                    let frees = recent(starts, now).min().map(|at| at + HOUR);
                    format!(
                        "hourly ceiling {limit} for reader starts, frees by {}",
                        frees.map_or_else(|| "-".to_owned(), stamp)
                    )
                }
            }));
        }
        let permission = self
            .pick(epoch, duty.provider)
            .await
            .map_err(|stop| match stop {
                Stop::Held { detail, .. } => Some(detail),
                Stop::Missing(_) | Stop::Unavailable => None,
            })?;
        if self.spend_held() || self.halted().await {
            return Err(None);
        }
        Ok(permission)
    }

    /// The duty's moves, once a pass: a session for each yield, or its escalation.
    pub(in crate::run) async fn adjudicate(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        sessions: Sessions<'p>,
    ) {
        let Sessions {
            duty,
            mut starts,
            due,
            _pass,
        } = sessions;
        let mut hold = None;
        for Due { line, stalled } in &due {
            if self.interrupt.wait(Duration::ZERO).await {
                return;
            }
            if stalled.len() >= duty.tries {
                match escalate(epoch, self.key, line, stalled, duty.tries).await {
                    Ok(written) => {
                        tracing::info!(
                            card = line.card,
                            "cm run: {ADJUDICATE}: escalated {} after {} starts ended without a move: {}",
                            line.card,
                            stalled.len(),
                            stalled.join(" ")
                        );
                        if let Err(error) = ctx.answer(&written) {
                            tracing::info!("cm run: {ADJUDICATE}: {error}");
                        }
                    }
                    Err(error) => tracing::info!(
                        card = line.card,
                        "cm run: {ADJUDICATE}: escalating {}: {error}",
                        line.card
                    ),
                }
                continue;
            }
            let permission = match self.reader_permission(epoch, &duty, &starts).await {
                Ok(grant) => grant,
                Err(reason) => {
                    hold = reason;
                    break;
                }
            };
            let now = tokens::now();
            match start(
                (epoch, self.cm),
                self.key,
                (&duty, &permission),
                Record::new(epoch, &line.card, line.opened, now),
                None,
                self.refusals,
            ) {
                Ok(launch) => {
                    self.started_on(&permission);
                    let account = permission.login.account().to_string();
                    tracing::info!(
                        card = line.card,
                        %launch,
                        account,
                        "cm run: {ADJUDICATE}: started {launch} for {} on {account}",
                        line.card
                    );
                    self.notices.status.running.push(Running {
                        card: line.card.clone(),
                        opened: line.opened,
                    });
                    starts.push(now);
                }
                Err(error) => tracing::info!(
                    card = line.card,
                    "cm run: {ADJUDICATE}: starting for {}: {error}",
                    line.card
                ),
            }
        }
        self.notices.adjudication(hold);
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum Job {
    Adjudicate { opened: Option<u64> },
    Forecast(preceptor::Task),
}

/// Publish the start under the pass lock before handing the log lock to the worker.
fn start(
    (epoch, cm): (&Id, &Path),
    key: &Path,
    (duty, permission): (&Duty<'_>, &Permission),
    record: Record,
    forecast: Option<preceptor::Task>,
    refusals: &mut Refusals,
) -> Result<Id, Error> {
    let login = &permission.login;
    let launch = Id::random().map_err(|e| Error::Input(format!("no launch randomness: {e}")))?;
    let absolute = |path: PathBuf| std::path::absolute(&path).map_err(|e| Error::io(&path, e));
    let folder = absolute(duty.sessions.join(launch.as_str()))?;
    fs::create_dir_all(&folder).map_err(|e| Error::io(&folder, e))?;
    fs::create_dir_all(&duty.logs).map_err(|e| Error::io(&duty.logs, e))?;
    let mut command = worker_command(epoch, cm)?;
    let key = tokens::read_key(key)?;
    let good_for = i64::try_from(SESSION_WITH_GRACE).unwrap_or(i64::MAX);
    let grants = tempfile::Builder::new()
        .prefix(&format!("{launch}.tokens"))
        .rand_bytes(0)
        .tempdir_in(&duty.sessions)
        .map_err(|why| Error::io(&duty.sessions, why))?;
    let tokens = absolute(grants.path().to_owned())?;
    command.env("CM_TOKEN_DIR", &tokens);
    let issue = |slot: Slot<'_>, scopes| {
        tokens::mint_in(&tokens, &key, epoch, slot, scopes, slot.name(), good_for)
    };
    let job = if let Some(task) = forecast {
        let data = tokens::Templates::defaults()?;
        issue(Slot::Lane(preceptor::STAGE), data.list("run:record:lane")?)?;
        issue(Slot::Service("run"), data.list("forecast:seal:epoch")?)?;
        Job::Forecast(task)
    } else {
        for slot in [Slot::Service("read"), Slot::Service(ADJUDICATE)] {
            issue(slot, slot.default_list()?)?;
        }
        // The session's `cm` is this one, reading the session's tokens alone.
        let mut path = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .collect::<Vec<_>>();
        if let Some(dir) = cm.parent() {
            path.insert(0, dir.to_owned());
        }
        let path = std::env::join_paths(path)
            .map_err(|e| Error::Input(format!("cannot put cm on the session's PATH: {e}")))?;
        command.env("PATH", path);
        Job::Adjudicate {
            opened: record.opened,
        }
    };
    command
        .env("CM_EPOCH", epoch.as_str())
        .env("CM_MODEL", &duty.priced.model)
        .env("CM_EFFORT", &duty.priced.effort)
        .current_dir(&folder)
        .args([
            "adjudicate-worker",
            "--launch",
            launch.as_str(),
            "--card",
            &record.card,
        ])
        .arg("--logs")
        .arg(absolute(duty.logs.clone())?)
        .arg("--refusal")
        .arg(
            refusals
                .watch(&launch, login.account(), &duty.logs)?
                .argument()?,
        )
        .arg("--skill")
        .arg(&duty.skill)
        .args([
            "--kit",
            &serde_json::to_string(&duty.priced)
                .map_err(|e| Error::Input(format!("passing the kit to the reader: {e}")))?,
        ])
        .arg("--job")
        .arg(serde_json::to_string(&job).map_err(|e| Error::Input(e.to_string()))?);
    permissions::hand_over(&duty.command, duty.lanes, &mut command)?;
    command.arg("--").args(&duty.command.args);
    login.give(&mut command);
    let account = login.account().to_string();
    if let Err(error) = permission.current(refusals) {
        // No worker will take ownership of the session or remove its grants.
        if let Err(why) = fs::remove_dir(&folder) {
            tracing::warn!(%launch, %why, "could not remove unused adjudication folder");
        }
        return Err(error);
    }
    crate::setup::write(&duty.logs.join(format!("{launch}{RECORD}")), &record)?;
    detach(
        command,
        "cm adjudicate-worker",
        &duty.logs,
        &launch,
        Some((&account, &duty.priced)),
    )?;
    let _owned_by_worker = grants.keep();
    Ok(launch)
}

/// The loop's own move, once a yield's starts have all stalled: escalate, with a why that
/// names them. Only this request gets the right to decide.
async fn escalate(
    epoch: &Id,
    key: &Path,
    line: &types::YieldLine,
    launches: &[String],
    tries: usize,
) -> Result<types::Written, Error> {
    let card: Id = line.card.parse().map_err(Error::Input)?;
    let Some(opened) = line.opened else {
        return Err(Error::Input(
            "the write that opened it is no longer kept, so no why can name it".to_owned(),
        ));
    };
    let built = adjudicate::build(epoch, &card).await?;
    let moves = call!(
        with(epoch, "read")?,
        list_moves,
        epoch.as_str(),
        card.as_str()
    )?;
    let text = stalled_why(epoch, line, opened, &built, &moves, launches, tries)?;
    let checked = why::check(&text, types::MoveWord::Escalate, Path::new("."), &[])?;
    adjudicate::send(epoch, key, &card, checked.with_provenance(&built.hash)?).await
}

/// The why of the loop's escalation, as `take_move` documents one.
fn stalled_why(
    epoch: &Id,
    line: &types::YieldLine,
    opened: u64,
    built: &Built,
    moves: &types::Moves,
    launches: &[String],
    tries: usize,
) -> Result<String, Error> {
    use toml::Value::{Array, Integer, String as Text, Table};
    let text = |s: &str| Text(s.to_owned());
    let table = |pairs: Vec<(&str, toml::Value)>| {
        Table(pairs.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    };
    let logs: Vec<String> = launches.iter().map(|l| format!("{l}.log")).collect();
    let generation = i64::try_from(built.seen.detail.generation)
        .map_err(|e| Error::Input(format!("generation: {e}")))?;
    let revision = i64::try_from(opened).map_err(|e| Error::Input(format!("opened: {e}")))?;
    let alternatives = moves
        .moves
        .iter()
        .filter(|m| m.move_ != types::MoveWord::Escalate)
        .map(|m| {
            let mut pairs = vec![("move", Text(m.move_.to_string()))];
            if let Some(dependents) = m.dependents {
                pairs.push(("dependents", Text(dependents.to_string())));
            }
            pairs.push((
                "why_not",
                text("only a reader can decide, and no reader decided this yield. The runner can only escalate"),
            ));
            table(pairs)
        })
        .collect();
    let why = table(vec![
        ("move", text("escalate")),
        (
            "rule",
            Text(format!(
                "the runner escalates after [run] adjudicate_tries = {tries} reader sessions end without a move"
            )),
        ),
        ("confidence", text("high")),
        (
            "falsifier",
            text(
                "a decide or escalate on this yield written by one of the starts named in the evidence: the yield would then not have been listed after it ended",
            ),
        ),
        (
            "yield",
            table(vec![
                ("epoch", text(epoch.as_str())),
                ("card", text(&line.card)),
                ("generation", Integer(generation)),
                ("revision", Integer(revision)),
            ]),
        ),
        (
            "evidence",
            Array(vec![table(vec![
                ("kind", text("card")),
                ("ref", text(&line.card)),
                (
                    "says",
                    Text(format!(
                        "reader sessions {} ended with this yield still listed. See {} in the runner's adjudicate logs",
                        launches.join(", "),
                        logs.join(", ")
                    )),
                ),
            ])]),
        ),
        ("alternatives", Array(alternatives)),
    ]);
    toml::to_string(&why).map_err(|e| Error::Input(format!("the why does not encode: {e}")))
}

/// A detached reader. Its temporary grants belong only to this launch.
#[derive(clap::Args)]
pub(crate) struct AdjudicateWorker {
    #[arg(long)]
    launch: Id,
    #[arg(long)]
    card: Id,
    #[arg(long, value_parser = |s: &str| serde_json::from_str::<Box<Job>>(s))]
    job: Box<Job>,
    #[arg(long)]
    skill: PathBuf,
    /// The harness, model, effort and price its spend is recorded with.
    #[arg(long, value_parser = |s: &str| serde_json::from_str::<Box<Kit>>(s))]
    kit: Box<Kit>,
    #[arg(long, hide = true)]
    logs: PathBuf,
    #[arg(long, hide = true, value_parser = |s: &str| serde_json::from_str::<Watch>(s))]
    refusal: Watch,
    /// The lane table the command's `{permissions}` go by.
    #[arg(long, hide = true)]
    permissions: Option<PathBuf>,
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

enum Finish<'a> {
    Adjudicate {
        hash: String,
        opened: Option<u64>,
    },
    Forecast {
        task: &'a preceptor::Task,
        commit: String,
    },
}

impl AdjudicateWorker {
    pub(crate) async fn run(self, ctx: &Ctx) -> Result<(), Error> {
        if !std::env::var_os(RUN_WORKER_LAUNCH).is_some_and(|id| id == self.launch.as_str()) {
            return Err(Error::Input(
                "adjudicate-worker requires a matching loop launch".into(),
            ));
        }
        let tokens = self
            .logs
            .with_file_name("sessions")
            .join(format!("{}.tokens", self.launch));
        if tokens != tokens::root()? {
            return Err(Error::Input(
                "adjudicate-worker needs its own session token directory".into(),
            ));
        }
        let ended = self.session(ctx.epoch()?).await;
        if let Err(error) = fs::remove_dir_all(&tokens) {
            eprintln!(
                "cm adjudicate-worker: the session's tokens at {} were not removed: {error}",
                tokens.display()
            );
        }
        ended
    }

    async fn session(&self, epoch: &Id) -> Result<(), Error> {
        let skill = fs::read_to_string(&self.skill).map_err(|e| Error::io(&self.skill, e))?;
        let dir = std::env::current_dir().map_err(|e| Error::io(Path::new("."), e))?;
        match &*self.job {
            Job::Adjudicate { opened, .. } => {
                let built = adjudicate::build(epoch, &self.card).await?;
                self.read(
                    epoch,
                    &dir,
                    prompt(epoch, &self.card, &self.skill, &skill, &built),
                    built.seen.detail.generation,
                    &built.pins(),
                    Finish::Adjudicate {
                        hash: built.hash,
                        opened: *opened,
                    },
                )
                .await
            }
            Job::Forecast(task) => {
                let (card, commit) = task.prepare(epoch, &self.card, &dir)?;
                self.read(
                    epoch,
                    &dir,
                    format!("{skill}\n\n{card}"),
                    task.generation,
                    std::slice::from_ref(&task.file),
                    Finish::Forecast { task, commit },
                )
                .await
            }
        }
    }

    async fn read(
        &self,
        epoch: &Id,
        dir: &Path,
        prompt: String,
        generation: u64,
        pins: &[types::Pin],
        finish: Finish<'_>,
    ) -> Result<(), Error> {
        let until = tokens::now() + SESSION_WITH_GRACE;
        let kit = &self.kit;
        let (stage, span, ends) = match &finish {
            Finish::Adjudicate { opened, .. } => (
                ADJUDICATE,
                "cm.adjudicator",
                Ends::WithWrite {
                    until,
                    generation,
                    pins,
                    kit,
                    opened: *opened,
                },
            ),
            Finish::Forecast { .. } => (
                preceptor::STAGE,
                "cm.preceptor",
                Ends::Private { until, kit },
            ),
        };
        let packet = dir.join(PACKET);
        if let Some(parent) = packet.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        fs::write(&packet, prompt).map_err(|e| Error::io(&packet, e))?;
        let account = telemetry::account();
        let launch = Launch {
            epoch: epoch.as_str(),
            id: Some(self.launch.as_str()),
            card: Some(self.card.as_str()),
            card_kind: None,
            lane: stage,
            account: account.as_deref(),
        };
        let trace = Span::new(span, launch);
        let command = Line::handed(
            &self.kit.harness,
            self.command.clone(),
            self.permissions.as_deref(),
        )?;
        let mut run = harness::ran(dir, &command, None, &trace, launch, ends, || Ok(()))?;
        (self.refusal).commands(run.refused, launch, run.attempt_id.as_ref());
        let refusal = account
            .as_deref()
            .and_then(|name| run.account_refusal(name));
        if let Some(refusal) = &refusal {
            self.refusal.refused(refusal, run.used_tokens);
            if !run.used_tokens && matches!(finish, Finish::Adjudicate { .. }) {
                let marker = exemption(&self.logs, self.launch.as_str());
                if let Err(error) = fs::write(&marker, []) {
                    eprintln!(
                        "cm adjudicate-worker: cannot record stall exemption {}: {error}",
                        marker.display()
                    );
                }
            }
        }
        let (hash, pending) = match finish {
            Finish::Adjudicate { hash, .. } => (Some(hash), None),
            Finish::Forecast { task, commit } => {
                // A private session id belongs only in the seal. Save the answer before
                // either API write, but even an invalid answer must get its run.
                let session = run.session_id.take();
                let success = matches!(&run.status, Ran::Exited(status) if status.success())
                    && refusal.is_none()
                    && !run.failed_turn();
                let pending = success.then(|| task.save(self, commit, session));
                (run.packet_hash.take(), pending)
            }
        };
        let lane: Id = stage.parse().map_err(Error::Input)?;
        let whose = spend::Whose {
            epoch,
            card: self.card.clone(),
            lane: &lane,
            launch: Some(&self.launch),
            generation: Some(generation),
            packet_hash: hash.as_deref(),
            pins: Some(pins),
        };
        let kit = Some((*self.kit).clone());
        let recorded = async {
            let record = spend::ended(whose, kit, &command.args, &mut run, &trace)?;
            if matches!(self.job.as_ref(), Job::Forecast(_)) {
                eprintln!(
                    "cm {stage}: card {} cost_usd={:?}",
                    self.card, record.cost_usd
                );
                let path = self.logs.join(format!("{}.cost", self.launch));
                if let Err(error) = crate::setup::write(&path, &record.cost_usd) {
                    eprintln!("cm {stage}: cannot save cost for status: {error}");
                }
            }
            let slot = match self.job.as_ref() {
                Job::Adjudicate { .. } => Slot::Service(ADJUDICATE),
                Job::Forecast(_) => Slot::from(&lane),
            };
            record.enqueue(slot).await
        };
        if let Err(error) = recorded.await {
            eprintln!("cm {stage}: could not record spend: {error}");
        }
        if let Some(saved) = pending {
            saved?.seal(epoch, &self.card).await?;
        }
        match run.status {
            Ran::Exited(status) => eprintln!("cm {stage}: the session ended: {status}"),
            Ran::Cut { .. } => eprintln!(
                "cm {stage}: the session was stopped after {} minutes",
                SESSION / 60
            ),
            Ran::Cancelled => eprintln!("cm {stage}: the session was cancelled"),
        }
        Ok(())
    }
}

/// What the session is handed: its one job, the commands as this cm takes them, the skill
/// file as read, and the packet with its SHA-256.
fn prompt(epoch: &Id, card: &Id, path: &Path, skill: &str, built: &Built) -> String {
    let version = crate::CLI_VERSION;
    let (packet, hash) = (&built.packet, &built.hash);
    format!(
        "You adjudicate one yield of epoch {epoch}: {card}. Make one successful write on it, with \
         `cm decide` or `cm escalate`, and then end the session. The only other write allowed is \
         publishing a replacement as described below.

The `cm` on your PATH is cm {version}, reading this session's tokens. Wherever the skill below \
shows another form of a command, use these:

- `cm packet --card {card}` prints the packet, given below as it was read when this session \
started. Its last line is the SHA-256 a write is given. Read it again before you write if it may \
have changed, and decide on what it shows.
- `cm moves --card {card}` lists the moves that would go through now, and those refused.
- `cm decide --card {card} <drop|resume> --why-file <file> --packet-sha256 <sha256>` takes a move.
- `cm decide --card {card} replace --file <path> --at <commit> --on <lane> --why-file <file> --packet-sha256 <sha256>` \
replaces the subject when `cm moves` lists replace.
- `cm escalate --card {card} --why-file <file> --packet-sha256 <sha256>` escalates the yield.

For replace, you may first commit and push the new card's file and its why to main in the \
repository that holds the cards. This does not count as your one write on the yield.
{filing}

A refused \
replace wrote nothing on the yield. If the new file was refused, correct it, push it and run \
replace again with the new commit. If the line is stopped or replace is not listed, escalate \
the yield.

The why file is the TOML document the skill describes, without a `[provenance]` table: cm adds \
that. No command here takes `--generation` or `--reason`. Give `--checkout <owner>/<name>=<folder>` \
for each repository the why cites, cloned into this folder. A write cm or the API refuses has \
written nothing.

# The skill, as read from {path}

{skill}

# The packet

{packet}sha256 {hash}
",
        path = path.display(),
        filing = crate::git::filing_help()
    )
}
