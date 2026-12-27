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

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::super::gauge::{Account, Permission};
use super::super::wait::Running;
use super::super::{RUN_WORKER_LAUNCH, stamp};
use super::{
    Config, Folders, Gates, Login, Pass, Pick, Refusals, RunSettings, Watch, all_held, detach,
    logins, note, worker_command,
};
use crate::Ctx;
use crate::adjudicate::{self, Built, why};
use crate::api::{self, types};
use crate::error::Error;
use crate::harness::{self, Ends, Ran};
use crate::id::{Id, same};
use crate::lanes;
use crate::permissions::{self, Line};
use crate::plan::{call, with};
use crate::spend::{self, Kit};
use crate::telemetry::{self, Launch, Span};
use crate::tokens::{self, Grant};
use crate::worktree::PACKET;

/// The name the duty's logs, holds, telemetry and spend records go under.
const ADJUDICATE: &str = "adjudicate";

/// The lock a pass holds over the logs while it reads and writes start records.
const PASS_LOCK: &str = "adjudicate.lock";

/// How long a session may run before its harness is stopped: an hour. Its tokens end when
/// the harness's grace after that does.
const SESSION: u64 = 60 * 60;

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
    epochs: BTreeMap<String, EpochKit>,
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
    harness: String,
    model: String,
    effort: String,
    /// Retired, and refused by [`Table::retired`].
    profile: Option<toml::Value>,
    /// The profiles its sessions may start on, in place of `[run]`'s.
    profiles: Option<Vec<String>>,
}

impl EpochKit {
    fn profiles<'a>(&'a self, run: &'a RunSettings) -> Option<&'a [String]> {
        self.profiles.as_deref().or(run.profiles.as_deref())
    }
}

impl Table {
    /// Each epoch's kit: its harness and the profiles it may start on.
    pub(super) fn kits<'a>(
        &'a self,
        run: &'a RunSettings,
    ) -> impl Iterator<Item = (&'a str, &'a str, Option<&'a [String]>)> {
        self.epochs
            .iter()
            .map(|(epoch, kit)| (epoch.as_str(), kit.harness.as_str(), kit.profiles(run)))
    }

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
struct Duty<'a> {
    skill: PathBuf,
    logs: PathBuf,
    sessions: PathBuf,
    kit: &'a EpochKit,
    /// The kit with its price, as a spend record keeps it.
    priced: Kit,
    command: Line,
    /// The lane table, which the command's `{permissions}` go by.
    lanes: &'a Path,
    logins: Vec<Login<&'a str>>,
    tries: usize,
    ceiling: usize,
}

impl<'a> Duty<'a> {
    /// None when the settings start no adjudicators for `epoch`; every problem together
    /// when they start some but say too little to.
    fn read(config: &'a Config, epoch: &Id) -> Option<Result<Self, String>> {
        let table = config.runner.adjudicate.as_ref()?;
        let (name, kit) = table.kit(epoch)?;
        let skill = (table.skill.as_deref())
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| "no skill in [adjudicate]".to_owned())
            .and_then(|skill| {
                std::path::absolute(skill).map_err(|e| format!("skill {}: {e}", skill.display()))
            });
        let command = config
            .runner
            .command(&kit.harness, &kit.model, &kit.effort, &config.permissions)
            .map_err(|why| why.to_string());
        let logins = logins(&kit.harness, kit.profiles(&config.runner.run));
        // An alias is to be replaced, so its missing price is not worth a word.
        let model = lanes::alias(&kit.harness, &kit.model)
            .or_else(|| config.runner.unpriced(&kit.model))
            .map_or(Ok(()), |why| {
                Err(format!("[adjudicate.epochs.{name}]: {why}"))
            });
        match (skill, command, logins, model) {
            (Ok(skill), Ok(command), Ok(logins), Ok(())) => Some(Ok(Self {
                skill,
                logs: config.folders.adjudicator_logs(),
                sessions: config.folders.adjudicator_sessions(),
                kit,
                priced: config.runner.kit(&kit.harness, &kit.model, &kit.effort),
                command,
                lanes: &config.lanes,
                logins,
                tries: config.runner.run.adjudicate_tries,
                ceiling: config.runner.run.ceiling,
            })),
            (skill, command, logins, model) => Some(Err([skill.err(), command.err(), model.err()]
                .into_iter()
                .flatten()
                .chain(logins.err().into_iter().flatten())
                .collect::<Vec<_>>()
                .join(", "))),
        }
    }

    fn accounts(&self) -> Vec<Account<'a>> {
        self.logins.iter().map(|login| login.account()).collect()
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
    fn new(epoch: &Id, line: &types::YieldLine, at: u64) -> Self {
        Self {
            epoch: epoch.as_str().to_owned(),
            card: line.card.clone(),
            opened: line.opened,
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
        let record = Record::read(&path)?;
        let log = logs.join(format!("{launch}.log"));
        starts.push(Started {
            launch: launch.to_owned(),
            record,
            running: locked(&log)?,
        });
    }
    starts.sort_by_key(|start| start.record.at);
    Ok(starts)
}

/// Whether a worker holds the log: its worker locks it before it starts and holds it until it
/// exits. A start with no log never ran.
fn locked(log: &Path) -> Result<bool, Error> {
    match super::super::setup::lock_log(log) {
        Ok(lock) => Ok(lock.is_none()),
        Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The card of a launch recorded here whose session has ended, and its log's lock.
pub(super) fn ended(folders: &Folders, launch: &str) -> Result<Option<(String, fs::File)>, Error> {
    let logs = folders.adjudicator_logs();
    // It comes from a process's environment, and becomes a path component.
    let launch: Id = launch.parse().map_err(Error::Input)?;
    let ended = Record::read(&logs.join(format!("{launch}{RECORD}"))).and_then(|record| {
        let lock = super::super::setup::lock_log(&super::log_path(&logs, &launch))?;
        Ok(lock.map(|lock| (record.card, lock)))
    });
    match ended {
        Err(Error::Io { why, .. }) if why.kind() == ErrorKind::NotFound => Ok(None),
        ended => ended,
    }
}

/// Only a recorded launch can own a session. Its name becomes a path component.
pub(super) fn sessions(
    folders: &Folders,
    epoch: &Id,
) -> Result<Vec<(PathBuf, PathBuf, String)>, Error> {
    let (logs, root) = (folders.adjudicator_logs(), folders.adjudicator_sessions());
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

/// What the duty has to do this pass, read before the pass's first start of any kind so
/// that its gauges are too.
pub(in crate::run) struct Sessions<'a> {
    config: &'a Config,
    duty: Duty<'a>,
    /// When each start the logs hold was made.
    starts: Vec<u64>,
    due: Vec<Due>,
    /// The account this pass's sessions start on.
    picked: Option<Login<&'a str>>,
    /// Held until every record the pass writes is there.
    _pass: fs::File,
}

/// The starts that still hold a slot of the hourly ceiling.
fn recent(starts: &[u64], now: u64) -> impl Iterator<Item = u64> {
    let recent = move |at: &u64| now.saturating_sub(*at) < HOUR;
    starts.iter().copied().filter(recent)
}

impl<'p> Pass<'p> {
    /// Reads the duty's yields, and the gauges its sessions need. It reads its own settings:
    /// none for this epoch, and there is nothing to do.
    pub(in crate::run) async fn sessions(
        &mut self,
        epoch: &Id,
        gates: &mut Gates<'p, 'p>,
    ) -> Option<Sessions<'p>> {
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
        self.sessions_with(epoch, config, duty, gates)
            .await
            .unwrap_or_else(|error| {
                tracing::info!("cm run: {ADJUDICATE}: {error}");
                None
            })
    }

    async fn sessions_with(
        &mut self,
        epoch: &Id,
        config: &'p Config,
        duty: Duty<'p>,
        gates: &mut Gates<'p, 'p>,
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
        let wanted = due.iter().any(|due| due.stalled.len() < duty.tries)
            && recent(&starts, tokens::now()).count() < duty.ceiling
            && !self.interrupt.draining()
            && !self.spend_held().await;
        let picked = if wanted {
            match self.pick(&duty.logins, &config.accounts, gates).await {
                Pick::Start(login) => Some(login),
                Pick::Held => None,
                Pick::Interrupted => return Ok(None),
            }
        } else {
            None
        };
        Ok(Some(Sessions {
            config,
            duty,
            starts,
            due,
            picked,
            _pass: lock,
        }))
    }

    /// The duty's moves, once a pass: a session for each yield, or its escalation.
    pub(in crate::run) async fn adjudicate(
        &mut self,
        ctx: &Ctx,
        epoch: &Id,
        sessions: Sessions<'p>,
        gates: &mut Gates<'p, 'p>,
    ) {
        let Sessions {
            config,
            duty,
            mut starts,
            due,
            picked,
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
            if self.spend_held().await {
                break;
            }
            // The spend read can wait on the network, so look for a stop again.
            if self.halted().await {
                return;
            }
            let now = tokens::now();
            if recent(&starts, now).count() >= duty.ceiling {
                hold = Some(match duty.ceiling {
                    0 => "run.ceiling = 0 pauses starts".to_owned(),
                    limit => {
                        let frees = recent(&starts, now).min().map(|at| at + HOUR);
                        format!(
                            "hourly ceiling {limit} for adjudicator starts, frees by {}",
                            frees.map_or_else(|| "-".to_owned(), stamp)
                        )
                    }
                });
                break;
            }
            let login = picked.as_ref().filter(|login| {
                let account = login.account();
                let key = account.to_string();
                let Some(gauge) = gates
                    .get_mut(&account)
                    .filter(|_| !self.refused(Some(&key)))
                else {
                    return false;
                };
                let until = config.accounts.push_through.get(&key);
                match gauge.permission(account, until, OffsetDateTime::now_utc()) {
                    Permission::Start | Permission::Override(_) => true,
                    Permission::PushThrough(until) => {
                        gauge.announce(account, until);
                        true
                    }
                    Permission::Hold => false,
                }
            });
            let Some(login) = login else {
                if let Some(held) = all_held(self.refusals, gates, &duty.accounts()) {
                    self.notices.adjudication_accounts(&held);
                    return;
                }
                break;
            };
            match start(
                (epoch, self.cm),
                self.key,
                (&duty, login),
                line,
                now,
                self.refusals,
            ) {
                Ok(launch) => {
                    self.started_on(login, &duty.logins, gates);
                    let account = login.account().to_string();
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

/// One session for `line`: its folder and its own tokens, then the record, then the worker,
/// which holds the log until it exits. A start that fails after the record counts as a
/// stall, so it is tried again and, past the limit, escalated.
fn start(
    (epoch, cm): (&Id, &Path),
    key: &Path,
    (duty, login): (&Duty<'_>, &Login<&str>),
    line: &types::YieldLine,
    now: u64,
    refusals: &Refusals,
) -> Result<Id, Error> {
    let launch = Id::random().map_err(|e| Error::Input(format!("no launch randomness: {e}")))?;
    let absolute = |path: PathBuf| std::path::absolute(&path).map_err(|e| Error::io(&path, e));
    let folder = absolute(duty.sessions.join(launch.as_str()))?;
    let tokens = absolute(duty.sessions.join(format!("{launch}.tokens")))?;
    fs::create_dir_all(&folder).map_err(|e| Error::io(&folder, e))?;
    fs::create_dir_all(&duty.logs).map_err(|e| Error::io(&duty.logs, e))?;
    let key = tokens::read_key(key)?;
    let good_for = i64::try_from(SESSION + harness::LEFT).unwrap_or(i64::MAX);
    for grant in [
        Grant::Read,
        Grant::Adjudicate {
            epoch: epoch.clone(),
        },
    ] {
        tokens::mint_in(&tokens, &key, epoch, &grant, grant.name(), good_for)?;
    }
    let record = Record::new(epoch, line, now);
    let path = duty.logs.join(format!("{launch}{RECORD}"));
    let text = serde_json::to_vec(&record).map_err(|e| Error::Input(e.to_string()))?;
    let part = path.with_extension("part");
    fs::write(&part, text).map_err(|e| Error::io(&part, e))?;
    fs::rename(&part, &path).map_err(|e| Error::io(&path, e))?;
    let mut command = worker_command(epoch, cm)?;
    // The session's `cm` is this one, reading the session's tokens alone.
    let mut path =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect::<Vec<_>>();
    if let Some(dir) = cm.parent() {
        path.insert(0, dir.to_owned());
    }
    let path = std::env::join_paths(path)
        .map_err(|e| Error::Input(format!("cannot put cm on the session's PATH: {e}")))?;
    command
        .env("PATH", path)
        .env("CM_TOKEN_DIR", &tokens)
        .env("CM_EPOCH", epoch.as_str())
        .env("CM_MODEL", &duty.kit.model)
        .env("CM_EFFORT", &duty.kit.effort)
        .current_dir(&folder)
        .args([
            "adjudicate-worker",
            "--launch",
            launch.as_str(),
            "--card",
            &line.card,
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
                .map_err(|e| Error::Input(format!("passing the kit to the worker: {e}")))?,
        ])
        .arg("--tokens")
        .arg(&tokens);
    if let Some(opened) = line.opened {
        command.arg("--opened").arg(opened.to_string());
    }
    permissions::hand_over(&duty.command, duty.lanes, &mut command)?;
    command.arg("--").args(&duty.command.args);
    login.give(&mut command);
    let account = login.account().to_string();
    detach(
        command,
        "cm adjudicate-worker",
        &duty.logs,
        &launch,
        Some((&account, &duty.priced)),
    )?;
    Ok(launch)
}

/// The loop's own move, once a yield's starts have all stalled: escalate, with a why that
/// names them. It is sent with the loop's `adjudicate` token, minted on first need and
/// renewed with the others.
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
    let held = tokens::folder(epoch)?.join("adjudicate.jwt");
    if !held.try_exists().map_err(|e| Error::io(&held, e))? {
        let grant = Grant::Adjudicate {
            epoch: epoch.clone(),
        };
        let key = tokens::read_key(key)?;
        tokens::mint(&key, epoch, &grant, grant.name(), tokens::RENEWED)?;
        tracing::info!("adjudicate token minted");
    }
    let built = adjudicate::build(epoch, &card).await?;
    let moves = call!(
        with(epoch, "read")?,
        list_moves,
        epoch.as_str(),
        card.as_str()
    )?;
    let text = stalled_why(epoch, line, opened, &built, &moves, launches, tries)?;
    let checked = why::check(&text, types::MoveWord::Escalate, Path::new("."), &[])?;
    adjudicate::send(epoch, &card, checked.with_provenance(&built.hash)?).await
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
                text("the runner takes no move but escalate: deciding is an adjudicator's, and none of its starts on this yield decided"),
            ));
            table(pairs)
        })
        .collect();
    let why = table(vec![
        ("move", text("escalate")),
        (
            "rule",
            Text(format!(
                "the runner escalates a yield once [run] adjudicate_tries = {tries} adjudicator starts on it have ended without a move"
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
                        "the adjudicator starts {} each ended with this yield still listed, without a decide or escalate; their logs are {} in the runner's adjudicate logs",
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

/// The worker the loop starts for one session: it builds the packet with the session's
/// tokens, hands the harness the prompt on its standard input, and removes the tokens when
/// the harness ends, however it ends.
#[derive(clap::Args)]
pub(crate) struct AdjudicateWorker {
    #[arg(long)]
    launch: Id,
    #[arg(long)]
    card: Id,
    /// The event opening this yield, shared across its retries.
    #[arg(long)]
    opened: Option<u64>,
    /// The `cm-adjudicator` skill, handed over as read.
    #[arg(long)]
    skill: PathBuf,
    /// The session's token folder, which the worker removes when the session ends.
    #[arg(long)]
    tokens: PathBuf,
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

impl AdjudicateWorker {
    pub(crate) async fn run(self, ctx: &Ctx) -> Result<(), Error> {
        if !std::env::var_os(RUN_WORKER_LAUNCH).is_some_and(|id| id == self.launch.as_str()) {
            return Err(Error::Input(
                "adjudicate-worker requires a matching loop launch".into(),
            ));
        }
        let ended = self.session(ctx.epoch()?).await;
        if let Err(error) = fs::remove_dir_all(&self.tokens) {
            eprintln!(
                "cm adjudicate-worker: the session's tokens at {} were not removed: {error}",
                self.tokens.display()
            );
        }
        ended
    }

    async fn session(&self, epoch: &Id) -> Result<(), Error> {
        let skill = fs::read_to_string(&self.skill).map_err(|e| Error::io(&self.skill, e))?;
        let built = adjudicate::build(epoch, &self.card).await?;
        let dir = std::env::current_dir().map_err(|e| Error::io(Path::new("."), e))?;
        let packet = dir.join(PACKET);
        if let Some(parent) = packet.parent() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
        let prompt = prompt(epoch, &self.card, &self.skill, &skill, &built);
        fs::write(&packet, prompt).map_err(|e| Error::io(&packet, e))?;
        let account = telemetry::account();
        let launch = Launch {
            epoch: epoch.as_str(),
            id: Some(self.launch.as_str()),
            card: Some(self.card.as_str()),
            card_kind: None,
            lane: ADJUDICATE,
            account: account.as_deref(),
        };
        let trace = Span::new("cm.adjudicator", launch);
        let ends = tokens::now() + SESSION + harness::LEFT;
        let pins = built.pins();
        let command = Line::handed(
            &self.kit.harness,
            self.command.clone(),
            self.permissions.as_deref(),
        )?;
        let mut run = harness::ran(
            &dir,
            &command,
            None,
            &trace,
            launch,
            Ends::WithWrite {
                until: ends,
                generation: built.seen.detail.generation,
                pins: &pins,
                kit: &self.kit,
                opened: self.opened,
            },
            || Ok(()),
        )?;
        (self.refusal).commands(run.refused, launch, run.attempt_id.as_ref());
        if let Some(refusal) = account
            .as_deref()
            .and_then(|name| run.account_refusal(name))
        {
            self.refusal.refused(&refusal, run.used_tokens);
            if !run.used_tokens {
                let marker = exemption(&self.logs, self.launch.as_str());
                if let Err(error) = fs::write(&marker, []) {
                    eprintln!(
                        "cm adjudicate-worker: cannot record stall exemption {}: {error}",
                        marker.display()
                    );
                }
            }
        }
        let lane: Id = ADJUDICATE.parse().map_err(Error::Input)?;
        let whose = spend::Whose {
            epoch,
            card: self.card.clone(),
            lane: &lane,
            launch: Some(&self.launch),
            generation: Some(built.seen.detail.generation),
            packet_hash: Some(&built.hash),
            pins: Some(&pins),
        };
        let kit = Some((*self.kit).clone());
        if let Err(error) = spend::record(whose, kit, &command.args, &mut run, &trace).await {
            eprintln!("cm adjudicate-worker: could not record spend: {error}");
        }
        match run.status {
            Ran::Exited(status) => eprintln!("cm adjudicate-worker: the session ended: {status}"),
            Ran::Cut { .. } => eprintln!(
                "cm adjudicate-worker: the session was stopped after {} minutes",
                SESSION / 60
            ),
            Ran::Cancelled => eprintln!("cm adjudicate-worker: the session was cancelled"),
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
repository that holds the cards. This does not count as your one write on the yield. A refused \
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
        path = path.display()
    )
}
