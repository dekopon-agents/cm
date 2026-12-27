//! Only observations are reusable. Every launch needs its own API answer.
use std::time::{Duration, SystemTime};

use super::{Account, Login, Logins, Pass, Probe, Refusals, gauge};
use crate::api::{
    self,
    types::{AdmitWord, CandidateWord, HeldByWord, QuotaAccounts, QuotaAdmitBody, QuotaLogin},
};
use crate::error::Error;
use crate::id::Id;
use crate::plan::{call, with};
use crate::run::login::{Sample, hostname};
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
            return Err(Error::Input(format!(
                "no registered account. Run cm quota account add {} --provider {} --reason 'register login'",
                crate::work::shell_word(example),
                self.name()
            )));
        }
        if local.is_empty() {
            return Err(Error::Input("no registered Claude login here. Check cm quota account list and ~/.claude-<profile>".into()));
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
    call!(with(epoch, "read")?, list_quota_accounts)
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
    mut notices: Option<&mut Notices>,
    mut interrupt: Option<&mut super::Interrupt>,
) -> Result<(), Error> {
    let mut tasks = tokio::task::JoinSet::new();
    for login in logins {
        let name = login.account().to_string();
        if history.signed_out(&name) {
            continue;
        }
        let cached = history.samples.get(&name).is_some_and(|s| {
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
                    history.samples.insert(name, s);
                }
                Err(error) => {
                    history.samples.remove(&name);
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
    until: Option<u64>,
}

impl Permission {
    pub(crate) fn account(&self) -> String {
        self.login.account().to_string()
    }
    pub(crate) fn dir(&self) -> Option<&std::path::Path> {
        self.login.dir()
    }
    pub(crate) fn reason(&self) -> &str {
        &self.reason
    }

    pub(crate) fn check(&self, lane: &Id) -> Result<(), Error> {
        if self.expired() {
            return Err(Error::WorkerStartHeld {
                lane: lane.clone(),
                reason: format!(
                    "{} quota permission expired. Retry for a new decision",
                    self.login.account()
                ),
            });
        }
        Ok(())
    }

    pub(super) fn expired(&self) -> bool {
        self.until.is_some_and(|end| tokens::now() >= end)
    }

    pub(super) fn current(&self, refusals: &mut Refusals) -> Result<(), Error> {
        refusals.refresh()?;
        let name = self.login.account().to_string();
        let why = if refusals.logins.signed_out(&name) {
            "signed out during setup"
        } else if refusals.latest(&name) > self.refused {
            "refused during setup"
        } else if self.expired() {
            "quota permission expired during setup"
        } else {
            return Ok(());
        };
        Err(Error::Input(format!(
            "{name} {why}. Trying again next pass"
        )))
    }
}

pub(super) enum Decision {
    Start(Permission),
    Hold { detail: String, ceiling: bool },
}

async fn ask(
    epoch: &Id,
    provider: Provider,
    local: Vec<Login>,
    history: &Logins,
    refusals: Option<&Refusals>,
) -> Result<Decision, Error> {
    let latest = |name: &str| refusals.and_then(|r| r.latest(name));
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
            let refused_at = latest(&account).map(|at| {
                at.duration_since(SystemTime::UNIX_EPOCH)
                    .inspect_err(
                        |error| tracing::debug!(%account, %error, "refusal predates Unix epoch"),
                    )
                    .unwrap_or_default()
                    .as_secs()
            });
            QuotaLogin {
                account,
                signed_out,
                reading,
                refused_at,
            }
        })
        .collect();
    static MACHINE: std::sync::LazyLock<String> = std::sync::LazyLock::new(hostname);
    let body = QuotaAdmitBody {
        provider: provider.name().into(),
        machine: MACHINE.clone(),
        logins,
    };
    let answer = call!(with(epoch, "read")?, admit_quota, epoch.as_str(), &body)?;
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
        until: answer.until,
    }))
}

pub(super) async fn standalone(
    epoch: &Id,
    provider: Provider,
    only: Option<&str>,
    history: &mut Logins,
) -> Result<Decision, Error> {
    let registered = accounts(epoch)
        .await
        .map_err(|e| Error::Input(format!("quota accounts: {e}")))?;
    let local = provider.local(&registered, only)?;
    for login in &local {
        let account = login.account();
        if history.signed_out(&account.to_string()) {
            history.observe(account, &Probe::ask(login.dir()));
        }
    }
    observe(&local, history, None, None).await?;
    ask(epoch, provider, local, history, None)
        .await
        .map_err(|e| Error::Input(format!("quota admit: {e}")))
}

pub(super) async fn worker(
    epoch: &Id,
    lane: &Id,
    provider: Provider,
    only: Option<&str>,
    history: &mut Logins,
) -> Result<Permission, Error> {
    let reason = match standalone(epoch, provider, only, history).await {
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
    pub(super) async fn pick(&mut self, epoch: &Id, provider: Provider) -> Option<Decision> {
        let registered = self
            .config
            .ok()?
            .accounts
            .get_or_init(|| accounts(epoch))
            .await;
        self.notices.read(Read::Accounts, registered);
        let registered = registered.as_ref().ok()?;
        let result = async {
            let local = provider.local(registered, None)?;
            observe(
                &local,
                &mut self.refusals.logins,
                Some(self.notices),
                Some(self.interrupt),
            )
            .await?;
            if self.interrupt.halted().await {
                return Ok(None);
            }
            self.refusals.refresh()?;
            ask(
                epoch,
                provider,
                local,
                &self.refusals.logins,
                Some(self.refusals),
            )
            .await
            .map(Some)
        }
        .await;
        self.notices.read(Read::Admit(provider), &result);
        result.ok().flatten()
    }

    pub(super) fn started_on(&mut self, permission: &Permission) {
        if let Some(message) = &permission.switch {
            tracing::info!("cm run: {message}");
        }
        self.refusals.logins.started(permission.login.account());
    }
}
