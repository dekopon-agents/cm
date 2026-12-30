//! Only observations are reusable. Every launch needs its own API answer.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use super::{Account, Login, Logins, Pass, Probe, Refusals, gauge, start_read};
use crate::api::{
    self,
    types::{AdmitWord, CandidateWord, HeldByWord, QuotaAccounts, QuotaAdmitBody, QuotaLogin},
};
use crate::error::Error;
use crate::id::Id;
use crate::plan::{call, with};
use crate::run::login::{Sample, Status, hostname};
use crate::run::refusal::{SignOut, Snapshot, folder, refused_at};
use crate::run::wait::{Notices, Read};
use crate::tokens;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::run) enum Provider {
    Codex,
    Claude,
}

impl Provider {
    pub(super) fn of(harness: &str) -> Result<Self, String> {
        match harness {
            "codex-exec" => Ok(Self::Codex),
            "claude-print" => Ok(Self::Claude),
            _ => Err(format!("unsupported harness {harness}")),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Codex => "openai-chatgpt-subscription",
            Self::Claude => "anthropic-subscription",
        }
    }

    pub(in crate::run) fn request(self, logins: Vec<QuotaLogin>) -> QuotaAdmitBody {
        static MACHINE: std::sync::LazyLock<String> = std::sync::LazyLock::new(hostname);
        QuotaAdmitBody {
            provider: self.name().into(),
            machine: MACHINE.clone(),
            logins,
        }
    }

    pub(super) fn local(
        self,
        registered: &QuotaAccounts,
        only: Option<&str>,
    ) -> Result<Vec<Login>, Error> {
        let mut found = false;
        let mut local = Vec::new();
        for row in &registered.accounts {
            if row.provider != self.name() || only.is_some_and(|name| name != row.account) {
                continue;
            }
            let account =
                Account::parse(&row.account).map_err(|why| Error::Input(why.to_string()))?;
            if self != account.provider() {
                return Err(Error::BadReply {
                    operation: "list_quota_accounts",
                    why: format!("{account} has provider {}", row.provider),
                });
            }
            found = true;
            match Login::read(account) {
                Ok(login) => local.push(login),
                Err(Error::Io { why, .. })
                    if why.kind() == std::io::ErrorKind::NotFound && only.is_none() =>
                {
                    tracing::debug!(%account, %why, "no local profile");
                }
                Err(error) => return Err(error),
            }
        }
        if !found {
            let example = only.unwrap_or(match self {
                Self::Codex => "codex",
                Self::Claude => "claude:example",
            });
            return Err(Error::MissingQuotaLogin(format!(
                "no registered account. Run cm quota account add {} --provider {} --reason 'register login'",
                crate::work::shell_word(example),
                self.name()
            )));
        }
        if local.is_empty() {
            return Err(Error::MissingQuotaLogin("no registered Claude login here. Check cm quota account list and ~/.claude-<profile>".into()));
        }
        Ok(local)
    }
}

impl Account<'_> {
    pub(super) fn provider(self) -> Provider {
        match self {
            Self::Codex => Provider::Codex,
            Self::Claude(_) => Provider::Claude,
        }
    }
}

pub(super) async fn accounts(epoch: &Id) -> Result<QuotaAccounts, Error> {
    start_read(async || call!(with(epoch, "read")?, list_quota_accounts)).await
}

enum Observation {
    Retry(Login, Box<gauge::Failure>),
    Done(Login, Option<Result<Sample, Box<gauge::Unread>>>, Probe),
}

// One bounded codexbar (plus its retry) and login check per local account.
// Drain all probes before returning, even if a task failed. No probe writes state.
async fn observe(
    logins: &[Login],
    history: &mut Logins,
    mut before: Option<&mut Snapshot>,
    mut notices: Option<&mut Notices>,
    mut interrupt: Option<&mut super::Interrupt>,
) -> Result<(), Error> {
    let mut tasks = tokio::task::JoinSet::new();
    for login in logins {
        let name = login.account().to_string();
        if history.signed_out(&name) {
            continue;
        }
        let cached = history.unread.contains(&name)
            || history.samples.get(&name).is_some_and(|s| {
                s.taken
                    .elapsed()
                    .is_ok_and(|age| age < Duration::from_secs(300))
            });
        let login = login.clone();
        tasks.spawn_blocking(move || {
            let dir = login.dir();
            let sample = if cached {
                None
            } else {
                let taken = SystemTime::now();
                match gauge::sample(dir) {
                    Ok(reading) => Some(Ok(Sample { taken, reading })),
                    Err(first) => return Observation::Retry(login, Box::new(first)),
                }
            };
            let probe = Probe::ask(dir);
            Observation::Done(login, sample, probe)
        });
    }
    let mut failure = None;
    while let Some(result) = tasks.join_next().await {
        let (login, sample, probe) = match result {
            Ok(Observation::Retry(login, first)) => {
                if let Some(signals) = interrupt.as_deref_mut()
                    && signals.halted().await
                {
                    continue;
                }
                tasks.spawn_blocking(move || {
                    let taken = SystemTime::now();
                    let sample =
                        gauge::retry(login.dir(), *first).map(|reading| Sample { taken, reading });
                    let probe = Probe::ask(login.dir());
                    Observation::Done(login, Some(sample), probe)
                });
                continue;
            }
            Ok(Observation::Done(login, sample, probe)) => (login, sample, probe),
            Err(error) => {
                failure = Some(Error::Input(format!("checking login: {error}")));
                continue;
            }
        };
        let account = login.account();
        let name = account.to_string();
        history.observe(account, &probe);
        if matches!(probe.status, Status::SignedIn)
            && let Some(previous) = before.as_deref_mut()
        {
            previous.confirm(&name, history);
        }
        if history.signed_out(&name) {
            if notices.is_none() {
                eprintln!("cm: {account} {}", account.signed_out());
            }
            continue;
        }
        if let Some(sample) = sample {
            if let Some(n) = notices.as_deref_mut() {
                n.gauge(account, sample.as_ref().err().map(|e| (e.window(), e)));
            }
            match sample {
                Ok(s) => {
                    tracing::debug!(%account, ?s.reading, "quota gauge read");
                    if s.reading.windows.iter().all(|w| w.used_percent < 100.) {
                        history.clean.insert(name.clone(), s.taken);
                    }
                    history.samples.insert(name, s);
                }
                Err(error) => {
                    history.samples.remove(&name);
                    if notices.is_some() {
                        history.unread.insert(name);
                    }
                    tracing::debug!(%account, %error, "gauge unread");
                }
            }
        }
    }
    failure.map_or(Ok(()), Err)
}

pub(crate) struct Permission {
    pub(super) login: Login,
    pub(super) reason: String,
    pub(super) switch: Option<String>,
    refused: Option<SystemTime>,
    cleared: Option<BTreeSet<SignOut>>,
    records: PathBuf,
    until: Option<u64>,
}

impl Permission {
    pub(crate) fn account(&self) -> String {
        self.login.account().to_string()
    }
    pub(crate) fn dir(&self) -> Option<&Path> {
        self.login.dir()
    }
    pub(crate) fn reason(&self) -> &str {
        &self.reason
    }

    pub(crate) fn check(&self, lane: &Id) -> Result<(), Error> {
        if let Some(reason) = self.standalone_hold()? {
            return Err(Error::WorkerStartHeld {
                lane: lane.clone(),
                reason: format!("{} {reason}. Retry for a new decision", self.account()),
            });
        }
        Ok(())
    }

    pub(super) fn standalone_hold(&self) -> Result<Option<&'static str>, Error> {
        let name = self.account();
        let snapshot = Snapshot::read(&self.records)?;
        Ok(self.changed(
            snapshot.signed_out_since(&name, self.cleared.as_ref()),
            snapshot.latest.get(&name).copied(),
        ))
    }

    fn changed(&self, signed_out: bool, latest: Option<SystemTime>) -> Option<&'static str> {
        if signed_out {
            Some("signed out during setup")
        } else if latest > self.refused {
            Some("refused during setup")
        } else if self.until.is_some_and(|end| tokens::now() >= end) {
            Some("quota permission expired during setup")
        } else {
            None
        }
    }

    pub(super) fn current(&self, refusals: &mut Refusals) -> Result<(), Error> {
        refusals.refresh()?;
        let name = self.account();
        if let Some(why) = self.changed(
            refusals.logins.signed_out(&name),
            refusals.latest.get(&name).copied(),
        ) {
            return Err(Error::Input(format!(
                "{name} {why}. Trying again next pass"
            )));
        }
        Ok(())
    }
}

/// A hold can defer the rest of this provider's queue until the next pass.
/// A permission is consumed by one start and never goes into this map.
#[derive(Clone)]
pub(super) enum Stop {
    Missing(String),
    Held { detail: String, ceiling: bool },
    Unavailable,
}

pub(super) enum Decision {
    Start(Permission),
    Hold { detail: String, ceiling: bool },
}

async fn ask(
    epoch: &Id,
    caller: tokens::Slot<'_>,
    provider: Provider,
    local: &[Login],
    history: &Logins,
    refusals: &BTreeMap<String, SystemTime>,
    records: &Path,
) -> Result<Decision, Error> {
    let latest = |name: &str| refusals.get(name).copied();
    let logins = local
        .iter()
        .map(|login| {
            let account = login.account().to_string();
            let signed_out = history.signed_out(&account);
            let reading = history
                .samples
                .get(&account)
                .filter(|_| !signed_out)
                .map(|sample| sample.reading.clone());
            let refused_at = refused_at(
                &account,
                latest(&account),
                history.clean.get(&account).copied(),
            );
            QuotaLogin {
                account,
                signed_out,
                reading,
                refused_at,
            }
        })
        .collect();
    let body = provider.request(logins);
    // Admission reserves nothing. Only the decision we receive can authorize a start.
    let answer = start_read(async || {
        let client = with(epoch, caller).map_err(|why| match (&caller, &why) {
            (tokens::Slot::Service("admit"), Error::Io { why: cause, .. })
                if cause.kind() == std::io::ErrorKind::NotFound =>
            {
                Error::Input(format!(
                    "{why}. Ask the issuer for cm --epoch {epoch} token mint --key <file> --template quota:admit:epoch --for 1h"
                ))
            }
            _ => why,
        })?;
        call!(client, admit_quota, epoch.as_str(), &body)
    })
    .await?;
    if matches!(answer.permission, AdmitWord::Hold) {
        let ceiling = !answer.candidates.is_empty()
            && answer
                .candidates
                .iter()
                .all(|c| matches!(c.held_by, Some(HeldByWord::FiveHour | HeldByWord::Weekly)));
        let detail = answer
            .candidates
            .iter()
            .map(|c| format!("{} {}", c.account, c.reason))
            .collect::<Vec<_>>()
            .join("; ");
        return Ok(Decision::Hold { detail, ceiling });
    }
    let invalid = || Error::BadReply {
        operation: "admit_quota",
        why: "permission must name an available local login".into(),
    };
    let name = answer.account.as_deref().ok_or_else(invalid)?;
    let login = local
        .iter()
        .find(|l| l.account().to_string() == name && !history.signed_out(name))
        .ok_or_else(invalid)?;
    let candidate = answer
        .candidates
        .iter()
        .find(|c| {
            c.account == name
                && matches!(
                    c.permission,
                    CandidateWord::Start | CandidateWord::PushThrough
                )
        })
        .ok_or_else(invalid)?;
    let switch = history.switch(login.account(), local.iter().map(Login::account), |old| {
        answer
            .candidates
            .iter()
            .find(|c| {
                c.account == old.to_string()
                    && matches!(
                        c.permission,
                        CandidateWord::Hold | CandidateWord::PushThrough
                    )
            })
            .map(|c| c.reason.clone())
    });
    Ok(Decision::Start(Permission {
        login: login.clone(),
        reason: candidate.reason.clone(),
        switch,
        refused: latest(name),
        cleared: history.cleared.get(name).cloned(),
        records: records.to_path_buf(),
        until: answer.until,
    }))
}

pub(super) async fn standalone(
    epoch: &Id,
    caller: tokens::Slot<'_>,
    provider: Provider,
    only: Option<&str>,
    settings: &Path,
    history: &mut Logins,
) -> Result<Decision, Error> {
    let registered = accounts(epoch)
        .await
        .map_err(|e| Error::Input(format!("quota accounts: {e}")))?;
    let local = provider.local(&registered, only)?;
    let dir = folder(&crate::setup::state_dir(epoch)?, "refusals", settings)?;
    // A positive probe supersedes only evidence already present before setup.
    // Keep the loop's records intact and check again both before admit and at dispatch.
    let mut before = Snapshot::read(&dir)?;
    for login in &local {
        let account = login.account();
        let name = account.to_string();
        if history.signed_out(&name) {
            let probe = Probe::ask(login.dir());
            history.observe(account, &probe);
            if matches!(probe.status, Status::SignedIn) {
                before.confirm(&name, history);
            }
        }
    }
    observe(&local, history, Some(&mut before), None, None).await?;
    let mut snapshot = Snapshot::read(&dir)?;
    for login in &local {
        let name = login.account().to_string();
        if snapshot.signed_out_since(&name, history.cleared.get(&name)) {
            history.worker_signed_out(&name);
        }
        if let Some(at) = history.usage.get(&name) {
            snapshot.refused(name, *at);
        }
    }
    ask(
        epoch,
        caller,
        provider,
        &local,
        history,
        &snapshot.latest,
        &dir,
    )
    .await
    .map_err(|e| Error::Input(format!("quota admit: {e}")))
}

pub(super) async fn worker(
    epoch: &Id,
    lane: &Id,
    caller: tokens::Slot<'_>,
    provider: Provider,
    only: Option<&str>,
    settings: &Path,
    history: &mut Logins,
) -> Result<Permission, Error> {
    let reason = match standalone(epoch, caller, provider, only, settings, history).await {
        Ok(Decision::Start(permission)) => return Ok(permission),
        Ok(Decision::Hold { detail, .. }) => detail,
        Err(error) => error.to_string(),
    };
    Err(Error::WorkerStartHeld {
        lane: lane.clone(),
        reason,
    })
}

impl Pass<'_> {
    pub(super) async fn pick(
        &mut self,
        epoch: &Id,
        provider: Provider,
    ) -> Result<Permission, Stop> {
        let local = self.observations(epoch, [provider]).await;
        if self.halted().await {
            return Err(Stop::Unavailable);
        }
        let reply = self.admit(epoch, provider, &local).await;
        self.decision(provider, reply)
    }

    /// Probe each provider once for the round. Only the observations are shared.
    pub(super) async fn observations(
        &mut self,
        epoch: &Id,
        providers: impl IntoIterator<Item = Provider>,
    ) -> BTreeMap<Provider, Vec<Login>> {
        let mut local = BTreeMap::new();
        for provider in providers {
            if local.contains_key(&provider) || self.stopped.contains_key(&provider) {
                continue;
            }
            if self.halted().await {
                break;
            }
            match self.probe(epoch, provider).await {
                Ok(logins) => {
                    local.insert(provider, logins);
                }
                Err(stop) => {
                    self.stopped.insert(provider, stop);
                }
            }
        }
        local
    }

    async fn probe(&mut self, epoch: &Id, provider: Provider) -> Result<Vec<Login>, Stop> {
        let registered = self
            .config
            .map_err(|_| Stop::Unavailable)?
            .accounts
            .get_or_init(|| accounts(epoch))
            .await;
        self.notices.read(Read::Accounts, registered);
        let registered = registered.as_ref().map_err(|_| Stop::Unavailable)?;
        let result = async {
            let local = provider.local(registered, None)?;
            observe(
                &local,
                &mut self.refusals.logins,
                None,
                Some(self.notices),
                Some(self.interrupt),
            )
            .await?;
            self.refusals.refresh()?;
            Ok(local)
        }
        .await;
        result.map_err(|error| {
            self.notices
                .read::<(), _>(Read::Admit(provider), &Err(&error));
            match error {
                Error::MissingQuotaLogin(why) => Stop::Missing(why),
                _ => Stop::Unavailable,
            }
        })
    }

    pub(super) async fn admit(
        &self,
        epoch: &Id,
        provider: Provider,
        local: &BTreeMap<Provider, Vec<Login>>,
    ) -> Option<Result<Decision, Error>> {
        Some(
            ask(
                epoch,
                "run".into(),
                provider,
                local.get(&provider)?,
                &self.refusals.logins,
                &self.refusals.latest,
                &self.refusals.dir,
            )
            .await,
        )
    }

    pub(super) fn decision(
        &mut self,
        provider: Provider,
        reply: Option<Result<Decision, Error>>,
    ) -> Result<Permission, Stop> {
        let Some(reply) = reply else {
            return Err(self
                .stopped
                .get(&provider)
                .cloned()
                .unwrap_or(Stop::Unavailable));
        };
        // A hold applies to later requests. Every request already sent has its own answer.
        self.notices.read(Read::Admit(provider), &reply);
        let stop = match reply {
            Ok(Decision::Start(grant)) => return Ok(grant),
            Ok(Decision::Hold { detail, ceiling }) => Stop::Held { detail, ceiling },
            Err(_) => Stop::Unavailable,
        };
        self.stopped.insert(provider, stop.clone());
        Err(stop)
    }

    pub(super) fn started_on(&mut self, permission: &Permission) {
        if let Some(message) = &permission.switch {
            tracing::info!("cm run: {message}");
        }
        self.refusals.logins.started(permission.login.account());
    }
}
