use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use opentelemetry::trace::FutureExt;
use serde::{Deserialize, Serialize};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinSet;

use super::{
    Event, Login, Profile, Report, Settings, State,
    terminal::{Screen, bridge_link},
};
use crate::api::{
    self,
    types::{
        AdmitWord, CandidateWord, HeldByWord, OperatorLine, OperatorWanted as Wanted,
        OperatorWindow, QuotaLogin, QuotaWindow,
    },
};
use crate::file_lock::FileLock;
use crate::plan::call;
use crate::run::{Version, gauge, instructions::Notices, login::Sample, refusal, repeat};
use crate::spawn::{BaseEnv, Class, Mode, Spec, Terminal};
use crate::tokens::{Token, now};
use crate::work::shell_word;
use crate::{Error, Id};

const GRACE: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(15);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Chat {
    id: String,
    #[serde(default)]
    history: History,
    profile: String,
    fresh: u64,
    restarts: u64,
}

/// A UUID reserves a name even before the first message. Once Claude
/// saves it, a missing transcript must never silently start an empty chat.
#[derive(Clone, Copy, Default, Serialize, Deserialize)]
enum History {
    Reserved,
    // Preserve the resume-only behavior of older state files.
    #[default]
    Saved,
}

#[derive(Default, Serialize, Deserialize)]
enum Retry {
    #[default]
    Ready,
    After(u64),
    Exhausted,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Saved {
    wanted: Wanted,
    chat: Option<Chat>,
    retries: Vec<u64>,
    retry: Retry,
    restarts: u64,
    restarts_since: u64,
}

impl Saved {
    fn failed(&mut self, at: u64) -> Event {
        self.retries.retain(|&t| at.saturating_sub(t) < 3600);
        if self.retries.len() >= 5 {
            self.retry = Retry::Exhausted;
            Event::RetryLimit
        } else {
            self.retry = Retry::After(at + (1 << self.retries.len()));
            self.retries.push(at);
            Event::RetryScheduled
        }
    }

    fn changed(&self, next: &Wanted) -> bool {
        let w = &self.wanted;
        (w.running, &w.profile, w.restarts, w.fresh)
            != (next.running, &next.profile, next.restarts, next.fresh)
    }

    fn pending(&self) -> Option<Event> {
        let w = &self.wanted;
        let Some(chat) = &self.chat else {
            return if w.fresh > 0 {
                Some(Event::FreshRequested)
            } else if w.restarts > 0 {
                Some(Event::RestartRequested)
            } else {
                None
            };
        };
        if chat.profile != w.profile {
            Some(Event::ProfileChanged)
        } else if chat.fresh != w.fresh {
            Some(Event::FreshRequested)
        } else if chat.restarts != w.restarts {
            Some(Event::RestartRequested)
        } else {
            None
        }
    }
}

enum Phase {
    Idle,
    Live {
        terminal: Terminal,
        screen: Screen,
        session: SessionFile,
    },
    Stopping {
        terminal: Terminal,
        deadline: Instant,
    },
    Blocked,
}

struct SessionFile {
    path: PathBuf,
    last: Option<Session>,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct Session {
    session_id: String,
    bridge_session_id: String,
    #[serde(default)]
    updated_at: serde_json::Value,
}

impl SessionFile {
    fn read(&self) -> io::Result<Session> {
        const LIMIT: u64 = 64 * 1024;
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)?;
        let mut bytes = Vec::new();
        file.take(LIMIT + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > LIMIT {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn observe(&mut self, id: &str, screen: &mut Screen, report: &mut Report) {
        if report.link.is_some() || report.login != Some(Login::Ready) || screen.missing_session {
            return;
        }
        // Claude may be rewriting this private file. Retry silently on the next turn.
        if let Ok(session) = self.read()
            && session.session_id == id
            && self.last.as_ref() != Some(&session)
            && let Some(link) = bridge_link(&session.bridge_session_id)
        {
            // A prompt without a newline may still be waiting for the idle check.
            screen.idle(report);
            if !screen.missing_session && report.login == Some(Login::Ready) {
                // Remember the file at disconnect even if we never had a link.
                self.last = Some(session);
                if !screen.disconnected {
                    screen.link(report, link);
                }
            }
        }
        screen.disconnected = false;
    }
}

#[derive(Clone, Default)]
struct Instructions {
    machine: Option<Id>,
    notices: Arc<Mutex<Notices>>,
}

struct Service {
    instructions: Instructions,
    name: String,
    settings: Settings,
    path: PathBuf,
    state: PathBuf,
    _lock: FileLock,
    saved: Saved,
    report: Report,
    phase: Phase,
    online: bool,
    launched: Option<Instant>,
    next: Instant,
}

fn session_id() -> Result<String, Error> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| Error::Input(format!("creating a session id: {e}")))?;
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let h = crate::hex(&bytes);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    ))
}

fn claude(profile: &Profile) -> Spec {
    let mut command = subscription("claude");
    command.env("CLAUDE_CONFIG_DIR", &profile.config_dir);
    command
}

fn subscription(program: &str) -> Spec {
    // Keep tool discovery and the local home, without passing the service's
    // credentials or provider settings to Claude, its tools or the gauge.
    let mut command = Spec::with_env(program, BaseEnv::Empty);
    for key in ["HOME", "PATH"] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    crate::telemetry::disable_content_logging(&mut command);
    command
}

fn auth_status(profile: &Profile, directory: &Path) -> Result<Login, Error> {
    if !profile
        .config_dir
        .try_exists()
        .map_err(|e| Error::io(&profile.config_dir, e))?
    {
        return Ok(Login::SignInRequired);
    }
    let status = claude(profile)
        .current_dir(directory)
        .args(["auth", "status"])
        .start("claude auth status", Mode::run(Class::Probe))?;
    let auth: serde_json::Value = serde_json::from_slice(&status.stdout).map_err(|error| {
        Error::Input(format!(
            "claude auth status returned unreadable JSON ({:?})",
            error.classify()
        ))
    })?;
    if auth["loggedIn"] == false {
        return Ok(Login::SignInRequired);
    }
    if !status.status.success()
        || auth["loggedIn"] != true
        || auth["authMethod"]
            .as_str()
            .is_some_and(|s| s != "claude.ai")
        || auth["apiProvider"]
            .as_str()
            .is_some_and(|s| s != "firstParty")
    {
        return Err(Error::Input(
            "check claude auth status and use a subscription login".into(),
        ));
    }
    Ok(Login::Ready)
}

enum Probe {
    SignedOut,
    Ready {
        version: Option<String>,
        reading: Option<Sample>,
    },
}

fn check(profile: &Profile, directory: &Path) -> Result<Probe, Error> {
    if auth_status(profile, directory)? != Login::Ready {
        return Ok(Probe::SignedOut);
    }
    let version = match claude(profile)
        .arg("--version")
        .start("claude --version", Mode::run(Class::Probe))
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .filter(|v| v.len() <= 24 && Version::parse(v).is_some())
            .map(str::to_owned),
        Ok(out) => {
            tracing::debug!(status=%out.status,"Claude version unavailable");
            None
        }
        Err(e) => {
            tracing::debug!(%e,"Claude version unavailable");
            None
        }
    };
    let mut meter = subscription("codexbar");
    meter.current_dir(directory);
    let taken = SystemTime::now();
    let reading = match gauge::sample_with(meter, Some(&profile.config_dir)) {
        Ok(reading) => Some(Sample { taken, reading }),
        Err(error) => {
            // Neither stderr nor the private JSON belongs in the supervisor log.
            match error {
                gauge::Failure::Run(e) => tracing::warn!(error = %e, "operator gauge failed"),
                gauge::Failure::Answer { why, .. } => tracing::warn!(%why, "operator gauge unread"),
            }
            None
        }
    };
    Ok(Probe::Ready { version, reading })
}

enum Admission {
    Room,
    Changed,
    Held(HeldByWord),
}

fn report_windows(report: &mut Report, windows: &[QuotaWindow]) {
    for window in windows {
        if !(0.0..=100.0).contains(&window.used_percent) {
            continue;
        }
        let value = Some(OperatorWindow {
            used_percent: window.used_percent,
            resets_at: window.resets_at,
        });
        match window.window.as_str() {
            "weekly" => report.weekly = value,
            "five_hour" => report.five_hour = value,
            _ => {}
        }
    }
}

impl Service {
    fn open(
        name: String,
        settings: Settings,
        path: &Path,
        instructions: Instructions,
    ) -> Result<Self, Error> {
        let dir = path.with_file_name(".cm-operators");
        let lock = repeat::lock_file(&dir, &format!("{name}.lock"))?;
        let lock = FileLock::try_lock(lock).map_err(|e| {
            Error::Input(format!(
                "cannot own operator {name}: {e}. Check for another service"
            ))
        })?;
        let state = dir.join(format!("{name}.json"));
        let profiles: Vec<_> = settings.profiles.iter().map(|p| p.label.clone()).collect();
        let profile = profiles
            .first()
            .ok_or_else(|| Error::Input("list an operator profile".into()))?
            .clone();
        let saved = match fs::read(&state) {
            Ok(bytes) => crate::strict::from_slice(&bytes).map_err(|e| {
                Error::Input(format!(
                    "restore {} before restarting: {e}",
                    state.display()
                ))
            })?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Saved {
                wanted: Wanted {
                    running: false,
                    profile: profile.clone(),
                    fresh: 0,
                    restarts: 0,
                },
                chat: None,
                retries: Vec::new(),
                retry: Retry::Ready,
                restarts: 0,
                restarts_since: now(),
            },
            Err(e) => return Err(Error::io(&state, e)),
        };
        let profile = profiles
            .iter()
            .find(|p| **p == saved.wanted.profile)
            .cloned()
            .unwrap_or(profile);
        let report = Report {
            state: State::Stopped,
            since: now(),
            uptime_seconds: 0,
            profile,
            profiles,
            cm_version: api::VERSION.to_owned(),
            claude_version: None,
            link: None,
            login: None,
            activity: None,
            context_percent: None,
            last_activity: None,
            five_hour: None,
            weekly: None,
            restarts: saved.restarts,
            restarts_since: saved.restarts_since,
            last_restart_reason: None,
            log: Vec::new(),
        };
        Ok(Self {
            instructions,
            name,
            settings,
            path: path.to_owned(),
            state,
            _lock: lock,
            saved,
            report,
            phase: Phase::Idle,
            online: true,
            launched: None,
            next: Instant::now(),
        })
    }

    fn save(&self) -> Result<(), Error> {
        let path = &self.state;
        let mut temp = tempfile::NamedTempFile::new_in(path.parent().unwrap_or(Path::new(".")))
            .map_err(|e| Error::io(path, e))?;
        serde_json::to_writer(&mut temp, &self.saved)
            .map_err(|e| Error::Input(format!("saving operator state: {e}")))?;
        temp.as_file().sync_all().map_err(|e| Error::io(path, e))?;
        temp.persist(path).map_err(|e| Error::io(path, e.error))?;
        Ok(())
    }

    fn event(&mut self, event: Event, exit_code: Option<i32>) {
        let log = &mut self.report.log;
        if log.len() == 50 {
            log.remove(0);
        }
        log.push(OperatorLine {
            at: now(),
            event,
            exit_code,
        });
        self.next = Instant::now();
    }

    fn state(&mut self, state: State) {
        if self.report.state != state {
            self.report.state = state;
            self.report.since = now();
            self.next = Instant::now();
        }
        if state == State::Stopped {
            self.report.weekly = None;
            self.report.five_hour = None;
        }
        if state != State::Running {
            self.report.link = None;
            self.report.activity = None;
            self.report.context_percent = None;
        }
    }

    /// Look only at file metadata. Check on reports (including shutdown)
    /// and again before launch in case Claude saved after our last poll.
    fn notice_history(&mut self) -> Result<(), Error> {
        let Some(chat) = &mut self.saved.chat else {
            return Ok(());
        };
        if matches!(chat.history, History::Saved) {
            return Ok(());
        }
        let Some(profile) = self
            .settings
            .profiles
            .iter()
            .find(|p| p.label == chat.profile)
        else {
            return Ok(());
        };
        let dir = &self.settings.directory;
        let path = crate::harness::transcript::project(dir, &profile.config_dir)
            .map_err(|e| Error::io(dir, e))?
            .join(format!("{}.jsonl", chat.id));
        match fs::metadata(&path) {
            Ok(meta) if meta.len() > 0 => {
                chat.history = History::Saved;
                self.save()
            }
            Ok(_) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io(&path, e)),
        }
    }

    async fn send(&mut self, epoch: &Id) -> Result<Wanted, Error> {
        let client = api::client_within(
            Some(&Token::read(epoch, "supervisor")?),
            Duration::from_secs(4),
        )?;
        self.report.uptime_seconds = self.launched.map_or(0, |time| time.elapsed().as_secs());
        // The launch gauge is a snapshot. Don't keep advertising it
        // through a long session or past the vendor's reset.
        if self.report.uptime_seconds >= 60 {
            self.report.weekly = None;
            self.report.five_hour = None;
        }
        for reading in [&mut self.report.weekly, &mut self.report.five_hour] {
            if reading
                .as_ref()
                .and_then(|r| r.resets_at)
                .is_some_and(|reset| reset <= now())
            {
                *reading = None;
            }
        }
        Ok(call!(client, report_operator, &self.name, &self.report)?.wanted)
    }

    async fn poll(&mut self, epoch: &Id) -> Result<bool, Error> {
        self.notice_history()?;
        self.next = Instant::now() + poll_interval();
        let wanted = match self.send(epoch).await {
            Ok(wanted) => {
                if !self.online {
                    self.event(Event::Reconnected, None);
                }
                self.online = true;
                wanted
            }
            Err(error) => {
                if self.online {
                    eprintln!(
                        "cm operator {}: cannot report: {error}. Retrying",
                        self.name
                    );
                    self.event(Event::ApiUnavailable, None);
                    self.next = Instant::now() + poll_interval();
                }
                self.online = false;
                return Ok(false);
            }
        };
        if !self.saved.changed(&wanted) {
            return Ok(false);
        }
        self.saved.wanted = wanted;
        self.next = Instant::now();
        self.saved.retry = Retry::Ready;
        self.saved.retries.clear();
        if matches!(self.phase, Phase::Blocked) {
            self.phase = Phase::Idle;
        }
        if matches!(self.phase, Phase::Idle) {
            self.report.last_restart_reason = None;
        }
        self.save()?;
        Ok(true)
    }

    fn repair(&mut self, login: Login) {
        let (event, command) = match login {
            Login::Ready => return,
            Login::ApprovalRequired => (Event::ApprovalRequired, "claude --remote-control"),
            Login::SignInRequired => (Event::SignInRequired, "claude auth login"),
        };
        if let Some(p) = self
            .settings
            .profiles
            .iter()
            .find(|p| p.label == self.report.profile)
        {
            eprintln!(
                "cm operator {} ({}): {login}. Run cd {} && CLAUDE_CONFIG_DIR={} {command}, then cm operator restart {}",
                self.name,
                p.label,
                shell_word(&self.settings.directory.to_string_lossy()),
                shell_word(&p.config_dir.to_string_lossy()),
                self.name
            );
        }
        self.report.last_restart_reason = Some(event);
        self.event(event, None);
        self.state(State::Failing);
    }

    fn failure(&mut self, event: Event, code: Option<i32>) -> Result<(), Error> {
        self.event(event, code);
        self.report.last_restart_reason = Some(event);
        self.state(State::Failing);
        let retry = self.saved.failed(now());
        self.event(retry, None);
        self.save()
    }

    fn launch(&mut self, profile: &Profile) -> Result<(), Error> {
        let mut command = claude(profile);
        command
            .current_dir(&self.settings.directory)
            .env("TERM", "xterm-256color")
            .env("FORCE_HYPERLINK", "1")
            .args([
                "--remote-control",
                &self.name,
                "--permission-mode",
                &self.settings.permission_mode,
                "--model",
                &self.settings.model,
                "--effort",
                &self.settings.effort,
            ]);
        let reason = self.saved.pending();
        let wanted = &self.saved.wanted;
        let (id, history) = match &self.saved.chat {
            Some(chat)
                if !matches!(reason, Some(Event::ProfileChanged | Event::FreshRequested)) =>
            {
                (chat.id.clone(), chat.history)
            }
            _ => (session_id()?, History::Reserved),
        };
        match history {
            History::Saved => {
                command.arg("--resume").arg(&id);
            }
            History::Reserved => {
                command
                    .arg("--session-id")
                    .arg(&id)
                    .arg("--append-system-prompt-file")
                    .arg(&self.settings.instructions);
                self.report.last_activity = None;
            }
        }
        let terminal = match command.terminal() {
            Ok(terminal) => terminal,
            Err(e) => {
                eprintln!("cm operator {}: starting Claude: {e}", self.name);
                return self.failure(Event::LaunchFailed, None);
            }
        };
        if self.saved.chat.is_some() {
            self.saved.restarts += 1;
            self.report.restarts = self.saved.restarts;
        }
        self.saved.chat = Some(Chat {
            id,
            history,
            profile: profile.label.clone(),
            restarts: wanted.restarts,
            fresh: wanted.fresh,
        });
        self.saved.retry = Retry::Ready;
        self.save()?;
        if matches!(
            self.report.last_restart_reason,
            Some(
                Event::WeeklyLimit
                    | Event::LaunchFailed
                    | Event::SignInRequired
                    | Event::ApprovalRequired
            )
        ) {
            self.report.last_restart_reason = reason;
        }
        self.launched = Some(Instant::now());
        self.phase = Phase::Live {
            session: SessionFile {
                path: profile
                    .config_dir
                    .join("sessions")
                    .join(format!("{}.json", terminal.pid())),
                last: None,
            },
            terminal,
            screen: Screen::default(),
        };
        self.state(State::Running);
        self.event(Event::Running, None);
        Ok(())
    }

    // The operator owns its login folder. Only the selected account goes to
    // admission, and only an ordinary subscription start can launch Claude.
    async fn admit(
        &mut self,
        epoch: &Id,
        account: &str,
        sample: Option<Sample>,
    ) -> Result<Admission, Error> {
        let dir = refusal::folder(&crate::setup::state_dir(epoch)?, "refusals", &self.path)?;
        let before = refusal::Snapshot::read(&dir)?;
        let latest = before.latest.get(account).copied();
        let sample = sample.filter(|s| {
            s.reading
                .windows
                .iter()
                .all(|w| (0.0..=100.0).contains(&w.used_percent))
        });
        let clean = sample
            .as_ref()
            .filter(|s| s.reading.windows.iter().all(|w| w.used_percent < 100.))
            .map(|s| s.taken);
        if let Some(s) = &sample {
            report_windows(&mut self.report, &s.reading.windows);
        }
        let signed_out = before.signed_out_since(account, None);
        let refused_at = refusal::refused_at(account, latest, clean);
        let unread = sample.is_none();
        let body = repeat::Provider::Claude.request(vec![QuotaLogin {
            account: account.into(),
            signed_out,
            reading: sample.filter(|_| !signed_out).map(|s| s.reading),
            refused_at,
        }]);
        let client = api::client_within(
            Some(&Token::read(epoch, "supervisor")?),
            Duration::from_secs(4),
        )?;
        let answer = call!(client, admit_quota, epoch.as_str(), &body)?;
        let invalid = || Error::BadReply {
            operation: "admit_quota",
            why: "expected a decision for the selected operator account".into(),
        };
        let candidate = answer
            .candidates
            .iter()
            .find(|c| c.account == account)
            .ok_or_else(invalid)?;
        if let Some(reading) = &candidate.reading {
            report_windows(&mut self.report, &reading.windows);
        }
        match (answer.permission, candidate.permission) {
            (AdmitWord::Hold, CandidateWord::Hold) => {
                return Ok(Admission::Held(candidate.held_by.ok_or_else(invalid)?));
            }
            (AdmitWord::PushThrough, CandidateWord::PushThrough) => {
                return Ok(Admission::Held(HeldByWord::Weekly));
            }
            (AdmitWord::Start, CandidateWord::Start)
                if answer.account.as_deref() == Some(account) && candidate.held_by.is_none() => {}
            _ => return Err(invalid()),
        }
        if unread {
            return Ok(Admission::Held(HeldByWord::Unread));
        }
        // A stop or profile change can arrive while admission is in flight.
        if self.poll(epoch).await? || !self.online {
            return Ok(Admission::Changed);
        }
        let after = refusal::Snapshot::read(&dir)?;
        if signed_out
            || after.signed_out_since(account, None)
            || refused_at.is_some()
            || after.latest.get(account).copied() > latest
        {
            return Ok(Admission::Held(HeldByWord::Refused));
        }
        if answer.until.is_some_and(|end| now() >= end) {
            return Err(Error::Input("quota permission expired during setup".into()));
        }
        Ok(Admission::Room)
    }

    async fn start(&mut self, epoch: &Id) -> Result<(), Error> {
        let Some(profile) = self
            .settings
            .profiles
            .iter()
            .find(|p| p.label == self.saved.wanted.profile)
            .cloned()
        else {
            eprintln!(
                "cm operator {}: requested profile missing. Use cm operator restart {} --profile with a listed profile",
                self.name, self.name
            );
            self.state(State::Failing);
            self.phase = Phase::Blocked;
            self.event(Event::LaunchFailed, None);
            return Ok(());
        };
        let rechecking = matches!(
            self.report.last_restart_reason,
            Some(Event::WeeklyLimit | Event::LaunchFailed)
        ) && self.report.profile == profile.label
            && self.report.state == State::Failing;
        if !rechecking {
            self.report.profile.clone_from(&profile.label);
            self.report.login = None;
            self.report.claude_version = None;
            self.report.weekly = None;
            self.report.five_hour = None;
            if let Some(reason) = self.saved.pending() {
                self.report.last_restart_reason = Some(reason);
                self.event(reason, None);
            }
            self.state(State::Starting);
            self.event(Event::Starting, None);
            if self.poll(epoch).await? {
                return Ok(());
            }
        }
        let login = profile.clone();
        let directory = self.settings.directory.clone();
        let instructions = self.instructions.clone();
        let mut meter = tokio::task::spawn_blocking(move || {
            // Keep polling during the fetch too, before the final admission and stop check.
            if let Some(machine) = instructions.machine {
                instructions
                    .notices
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .refresh(&machine, None);
            }
            check(&login, &directory)
        });
        // Keep polling while a vendor call is slow. An old answer never
        // authorizes a start after stop or a switch to another profile.
        let probe = loop {
            tokio::select! {
                result=&mut meter=>break result.map_err(|e|Error::Input(format!("checking operator login: {e}")))?,
                ()=tokio::time::sleep_until(self.next.into())=>{
                    if self.poll(epoch).await? {
                        return Ok(());
                    }
                }
            }
        };
        self.report.weekly = None;
        self.report.five_hour = None;
        let reading = match probe {
            Ok(Probe::SignedOut) => {
                self.report.login = Some(Login::SignInRequired);
                self.repair(Login::SignInRequired);
                self.phase = Phase::Blocked;
                return Ok(());
            }
            Ok(Probe::Ready { version, reading }) => {
                self.report.login = Some(Login::Ready);
                self.report.claude_version = version;
                Ok(reading)
            }
            Err(error) => {
                self.report.login = None;
                Err(error)
            }
        };
        let decision = match reading {
            Ok(sample) => self.admit(epoch, &profile.account, sample).await,
            Err(error) => Err(error),
        };
        let (hold, detail) = match decision {
            Ok(Admission::Changed) => return Ok(()),
            Ok(Admission::Room) => return self.launch(&profile),
            Ok(Admission::Held(HeldByWord::Weekly)) => {
                (Event::WeeklyLimit, "weekly reserve reached".to_owned())
            }
            Ok(Admission::Held(HeldByWord::FiveHour)) => {
                (Event::LaunchFailed, "five_hour reserve reached".to_owned())
            }
            Ok(Admission::Held(HeldByWord::Refused | HeldByWord::SignedOut)) => (
                Event::LaunchFailed,
                "vendor hold on this account".to_owned(),
            ),
            Ok(Admission::Held(HeldByWord::Unread)) => {
                (Event::LaunchFailed, "usage gauge unreadable".to_owned())
            }
            Err(e) => (Event::LaunchFailed, e.to_string()),
        };
        // Keep polling for a new instruction, but give a held account the
        // same minute between gauge probes as the loop's default pass.
        self.saved.retry = Retry::After(now() + hold_retry_seconds());
        if !rechecking || self.report.last_restart_reason != Some(hold) {
            self.state(State::Failing);
            self.report.last_restart_reason = Some(hold);
            self.event(hold, None);
            eprintln!(
                "cm operator {} ({}): {hold} ({detail}). Check the account reserve and usage or choose another profile with cm operator restart",
                self.name, profile.label
            );
        }
        Ok(())
    }

    fn stop(&mut self) -> Result<(), Error> {
        if let Phase::Live { terminal, .. } = std::mem::replace(&mut self.phase, Phase::Idle) {
            terminal.terminate().map_err(terminal_error)?;
            self.phase = Phase::Stopping {
                terminal,
                deadline: Instant::now() + GRACE,
            };
            self.report.link = None;
            self.event(Event::Stopping, None);
        }
        Ok(())
    }

    async fn observe(&mut self) -> Result<(), Error> {
        match &mut self.phase {
            Phase::Stopping { terminal, deadline } => {
                terminal.drain(|_| {}).map_err(terminal_error)?;
                let force = Instant::now() >= *deadline;
                if terminal.finish(force).map_err(terminal_error)?.is_some() {
                    if force {
                        self.event(Event::Killed, None);
                    }
                    self.phase = Phase::Idle;
                    self.launched = None;
                    self.state(State::Stopped);
                    self.event(Event::Stopped, None);
                }
            }
            Phase::Live {
                terminal,
                screen,
                session,
            } => {
                let before = (self.report.link.clone(), self.report.login);
                let mut quiet = true;
                terminal
                    .drain(|bytes| {
                        quiet = false;
                        screen.observe(bytes, &mut self.report);
                    })
                    .map_err(terminal_error)?;
                let exit = terminal.finish(false).map_err(terminal_error)?;
                if quiet || exit.is_some() {
                    screen.idle(&mut self.report);
                }
                if exit.is_none()
                    && let Some(chat) = &self.saved.chat
                {
                    session.observe(&chat.id, screen, &mut self.report);
                }
                let missing = screen.missing_session;
                if std::mem::take(&mut screen.check_login)
                    && self.report.login == Some(Login::Ready)
                    && let Some(profile) = self
                        .settings
                        .profiles
                        .iter()
                        .find(|p| p.label == self.report.profile)
                        .cloned()
                {
                    let directory = self.settings.directory.clone();
                    match tokio::task::spawn_blocking(move || auth_status(&profile, &directory))
                        .await
                    {
                        Ok(Ok(login)) => self.report.login = Some(login),
                        Ok(Err(e)) => tracing::warn!(%e,"operator login check failed"),
                        Err(e) => tracing::warn!(%e,"operator login task failed"),
                    }
                }
                if before.0 != self.report.link {
                    self.next = Instant::now();
                }
                if before.1 != self.report.login
                    && let Some(login) = self.report.login
                {
                    if login == Login::Ready {
                        self.state(State::Running);
                    } else {
                        self.repair(login);
                    }
                }
                if let Some(status) = exit {
                    self.launched = None;
                    self.phase = Phase::Idle;
                    if matches!(
                        self.report.login,
                        Some(Login::SignInRequired | Login::ApprovalRequired)
                    ) {
                        self.phase = Phase::Blocked;
                        self.state(State::Failing);
                    } else if missing
                        && !status.success()
                        && self
                            .saved
                            .chat
                            .as_ref()
                            .is_some_and(|c| matches!(c.history, History::Saved))
                    {
                        self.phase = Phase::Blocked;
                        self.state(State::Failing);
                        self.report.last_restart_reason = Some(Event::LaunchFailed);
                        self.event(Event::LaunchFailed, status.code());
                        eprintln!(
                            "cm operator {0}: Claude could not find the saved chat. Restore it and run cm operator restart {0}, or use cm operator fresh {0} to start over",
                            self.name
                        );
                    } else {
                        self.failure(
                            if status.code().is_none() {
                                Event::Killed
                            } else {
                                Event::Exited
                            },
                            status.code(),
                        )?;
                    }
                }
            }
            Phase::Blocked | Phase::Idle => {}
        }
        Ok(())
    }

    async fn step(&mut self, epoch: &Id) -> Result<(), Error> {
        self.observe().await?;
        let due = matches!(self.phase, Phase::Idle)
            && matches!(self.saved.retry,Retry::After(at) if now()>=at);
        if Instant::now() < self.next && !due {
            return Ok(());
        }
        self.poll(epoch).await?;
        if matches!(self.phase, Phase::Live { .. })
            && (!self.saved.wanted.running || self.saved.pending().is_some())
        {
            return self.stop();
        }
        if !matches!(self.phase, Phase::Idle) {
            return Ok(());
        }
        if !self.saved.wanted.running {
            self.state(State::Stopped);
            self.report.login = None;
            self.report.last_restart_reason = None;
            return Ok(());
        }
        match self.saved.retry {
            Retry::Exhausted => {
                if self.report.state != State::Failing {
                    self.report.last_restart_reason = Some(Event::RetryLimit);
                    self.state(State::Failing);
                    self.event(Event::RetryLimit, None);
                }
                return Ok(());
            }
            Retry::After(at) if now() < at => return Ok(()),
            Retry::Ready | Retry::After(_) => self.saved.retry = Retry::Ready,
        }
        self.start(epoch).await
    }

    async fn supervise(mut self, epoch: Id) -> Result<(), Error> {
        let mut term = signal(SignalKind::terminate()).map_err(terminal_error)?;
        let mut interrupt = signal(SignalKind::interrupt()).map_err(terminal_error)?;
        loop {
            tokio::select! {
                _=term.recv()=>break,
                _=interrupt.recv()=>break,
                result=self.step(&epoch)=>result?,
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if matches!(self.phase, Phase::Live { .. }) {
            self.stop()?;
        }
        while matches!(self.phase, Phase::Stopping { .. }) {
            self.observe().await?;
            if self.next <= Instant::now() {
                self.poll(&epoch).await?;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.state(State::Stopped);
        self.poll(&epoch).await?;
        Ok(())
    }
}

fn terminal_error(e: io::Error) -> Error {
    Error::Tool {
        command: "operator supervision".into(),
        why: e.to_string(),
    }
}

fn hold_retry_seconds() -> u64 {
    #[cfg(debug_assertions)]
    if std::env::var_os("CM_OPERATOR_FAST_RETRY").is_some() {
        return 2;
    }
    60
}

fn poll_interval() -> Duration {
    #[cfg(debug_assertions)]
    if let Ok(value) = std::env::var("CM_OPERATOR_POLL_MS") {
        return poll_interval_for(Some(&value));
    }
    poll_interval_for(None)
}

fn poll_interval_for(value: Option<&str>) -> Duration {
    if let Some(value) = value
        && let Ok(ms) = value.parse::<u64>()
    {
        return Duration::from_millis(ms.max(100));
    }
    POLL
}

pub(super) async fn run(epoch: &Id, path: &Path) -> Result<(), Error> {
    let runner = repeat::read_settings(path)?;
    let instructions = Instructions {
        machine: runner.machine,
        ..Instructions::default()
    };
    let settings = runner.operator;
    if settings.is_empty() {
        return Err(Error::Input(
            "add [operator.desk] and its profiles to the settings file".into(),
        ));
    }
    let services = settings
        .into_iter()
        .map(|(name, op)| Service::open(name, op, path, instructions.clone()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut tasks = JoinSet::new();
    for service in services {
        tasks.spawn(service.supervise(epoch.clone()).with_current_context());
    }
    while let Some(joined) = tasks.join_next().await {
        joined.map_err(|e| Error::Input(format!("operator service: {e}")))??;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_polls_are_fifteen_seconds_apart() {
        assert_eq!(poll_interval_for(None), Duration::from_secs(15));
    }

    #[test]
    fn debug_polls_have_a_hundred_millisecond_minimum() {
        assert_eq!(poll_interval_for(Some("200")), Duration::from_millis(200));
        assert_eq!(poll_interval_for(Some("1")), Duration::from_millis(100));
    }

    fn desk(dir: &Path) -> Service {
        let settings = Settings {
            directory: dir.to_owned(),
            instructions: dir.join("instructions"),
            model: "sonnet".into(),
            permission_mode: "plan".into(),
            effort: "high".into(),
            profiles: vec![Profile {
                label: "blue".into(),
                account: "claude:example".into(),
                config_dir: dir.join("blue"),
            }],
        };
        Service::open(
            "desk".into(),
            settings,
            &dir.join("settings.toml"),
            Instructions::default(),
        )
        .unwrap()
    }

    #[test]
    fn only_a_session_indicator_links_and_terminal_output_is_never_reported() {
        let dir = tempfile::tempdir().unwrap();
        let report = &mut desk(dir.path()).report;
        let mut screen = Screen::default();
        for line in [
            "Remote Control connected: https://claude.ai/code/session_Old\n",
            "\x1b]8;;https://claude.ai/code/session_Old\x07chat\x1b]8;;\x07",
            "\x1b]8;;https://claude.ai/code/session_Old?private\x07/rc\x1b]8;;\x07",
            "\x1b]8;;https://claude.ai/code/session_123456789012345678901234567890123\x07/rc\x1b]8;;\x07",
            "Context: 101%\nActivity: private\n",
        ] {
            screen.observe(line.as_bytes(), report);
            assert!(report.link.is_none());
        }
        assert!(report.activity.is_none() && report.context_percent.is_none());
        let indicator =
            b"\x1b]8;id=1;https://claude.ai/code/session_Demo01\x07\x1b[34m/rc\x1b[0m\x1b]8;;\x07";
        for byte in indicator {
            screen.observe(&[*byte], report);
            screen.idle(report);
        }
        assert_eq!(
            report.link.as_deref(),
            Some("https://claude.ai/code/session_Demo01")
        );
        screen.observe(
            b"\r\nRemote Control disconnected\r\nTrust this folder?\r\n",
            report,
        );
        assert!(report.link.is_some());
        assert_eq!(report.login, Some(Login::Ready));
        screen.observe(b"\rRemote\x1b[8GControl\x1b[16Gfailed\r", report);
        assert!(report.link.is_none());
        let mut screen = Screen::default();
        screen.observe(
            b"\x1b[2G\x1b[1mTrust\x1b[8Gthis\x1b[13Gfolder?\x1b[22m\r\r\n",
            report,
        );
        assert_eq!(report.login, Some(Login::ApprovalRequired));
        screen.observe(b"Select\x1b[8Glogin\x1b[14Gmethod:\r", report);
        assert_eq!(report.login, Some(Login::SignInRequired));
        assert!(!serde_json::to_string(report).unwrap().contains("private"));
    }

    #[test]
    fn session_file_ignores_unusable_data_and_retries() {
        let dir = tempfile::tempdir().unwrap();
        let report = &mut desk(dir.path()).report;
        report.login = Some(Login::Ready);
        let mut screen = Screen::default();
        let mut file = SessionFile {
            path: dir.path().join("session.json"),
            last: None,
        };
        file.observe("chat", &mut screen, report);
        assert!(report.link.is_none());
        for data in [
            r#"{"sessionId":"other","bridgeSessionId":"session_A"}"#,
            r#"{"sessionId":"chat"}"#,
            r#"{"sessionId":"chat","bridgeSessionId":"session_A""#,
            r#"{"sessionId":"chat","bridgeSessionId":"A"}"#,
            r#"{"sessionId":"chat","bridgeSessionId":"session_"}"#,
            r#"{"sessionId":"chat","bridgeSessionId":"session_é"}"#,
            r#"{"sessionId":"chat","bridgeSessionId":"session_A?private"}"#,
            r#"{"sessionId":"chat","bridgeSessionId":"session_123456789012345678901234567890123"}"#,
        ] {
            fs::write(&file.path, data).unwrap();
            file.observe("chat", &mut screen, report);
            assert!(report.link.is_none(), "{data}");
        }
        fs::write(
            &file.path,
            r#"{"sessionId":"chat","bridgeSessionId":"session_123456789012345678901234567890ab"}"#,
        )
        .unwrap();
        for (prompt, login) in [
            ("Trust this folder?", Login::ApprovalRequired),
            ("Please run /login", Login::SignInRequired),
        ] {
            report.login = Some(Login::Ready);
            let mut pending = Screen::default();
            pending.observe(prompt.as_bytes(), report);
            file.observe("chat", &mut pending, report);
            assert_eq!(report.login, Some(login));
            assert!(report.link.is_none());
        }
        report.login = Some(Login::Ready);
        file.observe("chat", &mut screen, report);
        assert!(report.link.is_some());
        screen.observe(b"Trust this folder?\nPlease run /login\n", report);
        assert_eq!(report.login, Some(Login::Ready));
        assert!(screen.check_login);
    }

    #[test]
    fn disconnect_suppresses_the_same_bridge_until_its_id_or_update_changes() {
        let dir = tempfile::tempdir().unwrap();
        let report = &mut desk(dir.path()).report;
        report.login = Some(Login::Ready);
        let mut screen = Screen::default();
        let mut file = SessionFile {
            path: dir.path().join("session.json"),
            last: None,
        };
        let disconnect = b"\rRemote Control disconnected\r";
        // The first disconnect can precede the first link.
        screen.observe(disconnect, report);
        for (id, updated, linked) in [
            ("A", 1, false),
            ("A", 1, false),
            ("B", 1, true),
            ("B", 1, false),
            ("B", 2, true),
        ] {
            let data = serde_json::json!({
                "sessionId":"chat", "bridgeSessionId": format!("session_{id}"), "updatedAt":updated,
                "private": linked
            });
            fs::write(&file.path, data.to_string()).unwrap();
            file.observe("chat", &mut screen, report);
            assert_eq!(
                report.link,
                linked.then(|| format!("https://claude.ai/code/session_{id}"))
            );
            if linked {
                screen.observe(disconnect, report);
                file.observe("chat", &mut screen, report);
                assert!(report.link.is_none());
            }
        }
    }

    #[test]
    fn retries_back_off_and_events_roll_over() {
        let dir = tempfile::tempdir().unwrap();
        let mut service = desk(dir.path());
        for i in 0..55 {
            service.event(Event::Exited, Some(i));
        }
        assert_eq!(service.report.log.len(), 50);
        assert_eq!(service.report.log[0].exit_code, Some(5));
        for (i, delay) in [1, 2, 4, 8, 16].into_iter().enumerate() {
            let at = 100 + i as u64;
            assert_eq!(service.saved.failed(at), Event::RetryScheduled);
            assert!(matches!(service.saved.retry, Retry::After(t) if t==at+delay));
        }
        assert_eq!(service.saved.failed(3699), Event::RetryLimit);
        assert_eq!(service.saved.failed(3700), Event::RetryScheduled);
    }
}
